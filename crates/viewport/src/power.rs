use crate::dbus::sync::connection::BuildBlocking as _;
// SPDX-License-Identifier: GPL-3.0-or-later
//
// Battery, lid and power profiles, for the bar and for the session.
//
// UPower is the one thing a laptop agrees on: a DisplayDevice that is the
// battery the bar should show, LidIsClosed for the hinge, and — on a
// different name — the power-profiles daemon for power-saver / balanced /
// performance. The compositor reads them rather than the shell, for the
// reason the shell reads nothing else either: the page has no bus.
//
// A thread of its own with a channel back, like MPRIS. UPower answers
// promptly on a healthy machine and not at all on one whose daemon has
// wedged; a compositor that waited on it would drop frames for a percentage.
//
// The sleep watch lives here too, on the same bus and the same shape but a
// thread of its own that is always on: the UPower worker above is idle until
// a battery widget or a lid policy wants it, and a desktop with neither still
// suspends — from the power menu, from a lid, from a `systemctl suspend` in a
// terminal. logind announces every one of those with PrepareForSleep, and the
// session must be locked before the machine goes down, whatever asked it to.

use crate::dbus::sync::proxy::BuildBlocking as _;
use crate::dbus::sync::ProxyExt as _;
use crate::dbus_util::Deadline;
use std::collections::HashMap;
use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::Arc;

use viewport_ipc::event::{PowerBattery, PowerSnapshot};

/// What closing the lid does.
///
/// Absent in the file is lock when a locker is configured, otherwise blank —
/// a laptop should do something, and a desktop has no lid so the setting
/// never fires. `"ignore"` turns it off.
///
/// The default is still read off `idle.lock_command` even though locking now
/// always means something — the shell's own screen where no command is named.
/// Deliberately conservative: a lid that locks by default on every laptop is
/// the better desktop, and it is also a machine whose PAM stack has to work
/// before the lid can be closed. Somebody who wants it writes `"lid": "lock"`,
/// which now works without a locker installed, and finds out at a keyboard
/// rather than at the bottom of a bag.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LidAction {
    Ignore,
    Lock,
    #[default]
    Blank,
    Suspend,
}

impl LidAction {
    /// Parse a config string. Unknown names are `None` so the caller can log
    /// them and keep whatever it had.
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim() {
            "ignore" => Some(Self::Ignore),
            "lock" => Some(Self::Lock),
            "blank" => Some(Self::Blank),
            "suspend" => Some(Self::Suspend),
            _ => None,
        }
    }

    /// What an absent `lid` key means. See the note on [`LidAction`] for why
    /// this still asks about the command rather than about locking.
    pub fn default_for(has_lock_command: bool) -> Self {
        if has_lock_command {
            Self::Lock
        } else {
            Self::Blank
        }
    }
}

/// What the thread sends the compositor.
#[derive(Debug)]
pub enum Message {
    Snapshot(PowerSnapshot),
    /// logind is about to suspend (`PrepareForSleep` with `true`). Lock the
    /// session now and answer on `ack`: the sleep watch holds a logind delay
    /// inhibitor and lets go of it only once the answer lands, so the lock is
    /// up before the machine goes down rather than racing it.
    PrepareForSleep {
        ack: mpsc::Sender<()>,
    },
    /// A power action the worker queued has been dealt with — issued to
    /// logind, or refused there (the refusal is in the log). Sent either way:
    /// it is what frees the compositor's one-in-flight gate, and a refusal
    /// that left the gate set would bar every later action for the session.
    ActionDone,
    /// The worker's bus connection or signal feed ended, so its handle and
    /// in-flight gate should be cleared for respawn on the next request.
    WorkerEnded,
}

/// The half the compositor keeps.
#[derive(Default)]
pub struct Power {
    worker: Option<mpsc::Sender<Command>>,
    /// The worker thread's liveness, set false as it exits. A worker that
    /// died with an action in flight will never send `ActionDone`, so without
    /// this the gate below would stay set for the rest of the session and
    /// every later action would be refused as already in flight.
    worker_alive: Option<Arc<AtomicBool>>,
    /// One logind action at a time. Set when an action is queued, cleared by
    /// [`Power::complete_action`] when the worker reports it dealt with (or
    /// by the next action itself when it finds the worker dead). A second
    /// request while this is set is refused rather than queued: queued
    /// behind the first, it would reach logind the moment the first call
    /// returned — two power actions for one click each.
    action_in_flight: bool,
    enabled: bool,
    /// Whether a battery widget is on the bar. Lid policy can keep the
    /// worker alive with this off; the shell is told anyway — its
    /// low-battery warnings are not the widget's to gate (see
    /// `handle_power`).
    widget: bool,
    events: Option<smithay::reexports::calloop::channel::Sender<Message>>,
}

impl Power {
    /// Where updates go. Called once, when the event loop has a source.
    pub fn attach(&mut self, events: smithay::reexports::calloop::channel::Sender<Message>) {
        self.events = Some(events);
        let enabled = self.enabled;
        self.enabled = false;
        self.set_enabled(enabled);
    }

    /// Whether a battery widget is on the bar. Callers keep the worker
    /// alive for a widget *or* a lid policy; telling the shell the snapshot
    /// is not gated on this (see `handle_power`).
    pub fn set_widget(&mut self, widget: bool) {
        self.widget = widget;
    }

    pub fn widget(&self) -> bool {
        self.widget
    }

    /// Whether anything wants this: a battery widget, or a lid policy.
    ///
    /// Off is the default only when both are off. A desktop with no battery
    /// widget and `"lid": "ignore"` should not be talking to UPower at all.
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
            match start(events) {
                Ok((worker, alive)) => {
                    self.worker = Some(worker);
                    self.worker_alive = Some(alive);
                }
                Err(e) => {
                    tracing::warn!("power: UPower is unavailable: {e:#}");
                    return;
                }
            }
        }
        self.send(Command::Enable(enabled));
    }

    /// Switch the power profile.
    ///
    /// `&mut self` for the same reason `suspend` is: a dead worker has to be
    /// let go of before the request can be given to a new one.
    pub fn set_profile(&mut self, profile: String) {
        self.send(Command::SetProfile(profile));
    }

    /// Ask logind to suspend. See [`Power::act`].
    pub fn suspend(&mut self) -> Result<(), Refusal> {
        self.act("suspend")
    }

    pub fn reboot(&mut self) -> Result<(), Refusal> {
        self.act("reboot")
    }

    pub fn poweroff(&mut self) -> Result<(), Refusal> {
        self.act("poweroff")
    }

    /// Ask logind to perform the named verb. The worker talks to the bus;
    /// this thread does not wait.
    ///
    /// `&mut self` for one reason and only one: any of the three may land on a
    /// machine with no battery widget and a lid policy of ignore, which is the
    /// one combination that keeps the worker from ever starting — the state that
    /// still wants to be able to turn off. `ensure_worker` closes that gap
    /// without changing what `enabled` means.
    ///
    /// The verb is parsed, not matched through: an unknown name is a
    /// refusal, never a queued guess. One action at a time, too: a second
    /// request while the first is in flight — from a double-click, a
    /// retrying client, or the lid closing over a menu action — is refused
    /// rather than queued behind it to reach logind a moment later. The
    /// worker sends [`Message::ActionDone`] when it has dealt with the
    /// call, which frees the gate ([`Power::complete_action`]); a dead
    /// worker frees it here instead, so one wedged thread cannot bar power
    /// actions for the rest of the session.
    pub fn act(&mut self, verb: &str) -> Result<(), Refusal> {
        let action = Action::parse(verb).ok_or_else(|| Refusal::UnknownAction(verb.to_owned()))?;
        if self.action_in_flight {
            // An in-flight action belongs to a live worker; a dead one's
            // completion will never arrive, so the gate is stale, not busy.
            // Liveness is asked twice because the flag alone can lie: it is
            // set as the thread finishes unwinding, so a queue whose reader
            // is already gone can still read as alive, and then the gate
            // would be answered `AlreadyInFlight` for good. A send is the
            // only thing that sees a dropped receiver, and a ping keeps that
            // check from becoming a second power action.
            if self.worker_dead() || !self.worker_listening() {
                tracing::warn!(
                    "power: the worker died with an action in flight; forgetting the handle"
                );
                self.worker = None;
                self.worker_alive = None;
                self.action_in_flight = false;
            } else {
                return Err(Refusal::AlreadyInFlight);
            }
        }
        if !self.ensure_worker() {
            return Err(Refusal::Unavailable);
        }
        let Some(worker) = self.worker.as_ref() else {
            return Err(Refusal::Unavailable);
        };
        // The gate is taken before the send, and handed back if the send is
        // refused: a dead worker must not leave the bit set, or the next
        // action would be refused as in flight behind a call that never
        // left. `send` drops the handle on that path, so the next action
        // respawns the worker.
        self.action_in_flight = true;
        if worker.send(Command::Action(action)).is_err() {
            tracing::warn!("power: the power worker is gone; the next action restarts it");
            self.worker = None;
            self.worker_alive = None;
            self.action_in_flight = false;
            return Err(Refusal::Unavailable);
        }
        Ok(())
    }

    /// The worker has dealt with the queued action: free the gate. Called
    /// from the compositor's message arm on [`Message::ActionDone`].
    pub fn complete_action(&mut self) {
        self.action_in_flight = false;
    }

    /// The worker reported its bus stream ended (or failed to connect): drop
    /// the handle, clear the in-flight gate, and reset the refresh coalescing
    /// bit so the next request spawns a fresh worker.
    pub fn worker_ended(&mut self) {
        tracing::warn!(
            "power: the worker reported its bus stream ended; the next request restarts it"
        );
        self.worker = None;
        self.worker_alive = None;
        self.action_in_flight = false;
        POWER_REFRESH_PENDING.store(false, Ordering::Release);
    }

    fn worker_dead(&self) -> bool {
        match &self.worker_alive {
            Some(alive) => !alive.load(Ordering::Acquire),
            None => self.worker.is_none(),
        }
    }

    /// Whether the worker is still reading its queue. `std::sync::mpsc` has
    /// no "is the receiver gone" question, so ask it the one way it answers:
    /// send, and read the refusal. The command carries no work
    /// ([`Command::Ping`]), so a live worker that is busy with an action
    /// queues nothing that logind would ever see.
    fn worker_listening(&self) -> bool {
        match self.worker.as_ref() {
            Some(worker) => worker.send(Command::Ping).is_ok(),
            None => false,
        }
    }

    /// Start the worker if it is not already running, so a one-shot power action
    /// has a bus to talk logind through. Returns whether a worker exists
    /// afterwards. Deliberately does not flip `enabled`: a menu row is one call,
    /// not a request to start drawing a battery the user did not ask for.
    ///
    /// Starting is cheap here by design — a thread and a channel, with the bus
    /// connection made on the worker's own time — so this can be called from
    /// the shutdown path without anyone waiting on dbus-daemon.
    fn ensure_worker(&mut self) -> bool {
        if self.worker.is_some() && !self.worker_dead() {
            return true;
        }
        self.worker = None;
        self.worker_alive = None;
        self.respawn()
    }

    fn respawn(&mut self) -> bool {
        let Some(events) = self.events.clone() else {
            return false;
        };
        POWER_REFRESH_PENDING.store(false, Ordering::Release);
        match start(events) {
            Ok((worker, alive)) => {
                if self.enabled {
                    let _ = worker.send(Command::Enable(true));
                }
                self.worker = Some(worker);
                self.worker_alive = Some(alive);
                true
            }
            Err(e) => {
                tracing::warn!("power: UPower is unavailable: {e:#}");
                false
            }
        }
    }

    fn send(&mut self, command: Command) {
        if self.worker.is_none() {
            if !worth_respawning(&command) || !self.respawn() {
                return;
            }
        }
        let Some(worker) = self.worker.take() else {
            return;
        };
        // A failed send means the worker thread is gone — the system bus never
        // answered, or a signal feed ended. Drop the handle and, for commands
        // worth a fresh worker, respawn immediately so a profile switch or
        // re-enable is not lost.
        match worker.send(command) {
            Ok(()) => {
                self.worker = Some(worker);
            }
            Err(mpsc::SendError(command)) => {
                tracing::warn!("power: the power worker is gone; the next action restarts it");
                self.worker_alive = None;
                self.action_in_flight = false;
                POWER_REFRESH_PENDING.store(false, Ordering::Release);
                if worth_respawning(&command) && self.respawn() {
                    if let Some(worker) = self.worker.as_ref() {
                        let _ = worker.send(command);
                    }
                }
            }
        }
    }
}

/// One power action a page can ask for, typed once it has been parsed.
///
/// The string comes from a page, so parsing is the whole allowlist: these
/// three names, exactly — no case-folding, no trimming, no aliases. Anything
/// else is a [`Refusal::UnknownAction`], before a worker or the gate is
/// touched.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Suspend,
    Reboot,
    Poweroff,
}

impl Action {
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "suspend" => Some(Self::Suspend),
            "reboot" => Some(Self::Reboot),
            "poweroff" => Some(Self::Poweroff),
            _ => None,
        }
    }

    /// The logind method this action issues.
    pub fn method(&self) -> &'static str {
        match self {
            Self::Suspend => "Suspend",
            Self::Reboot => "Reboot",
            Self::Poweroff => "PowerOff",
        }
    }

    /// The logind capability probe that gates this action.
    pub fn can_method(&self) -> &'static str {
        match self {
            Self::Suspend => "CanSuspend",
            Self::Reboot => "CanReboot",
            Self::Poweroff => "CanPowerOff",
        }
    }

    /// The verb as it arrived, for logs and refusals.
    pub fn verb(&self) -> &'static str {
        match self {
            Self::Suspend => "suspend",
            Self::Reboot => "reboot",
            Self::Poweroff => "poweroff",
        }
    }
}

/// Why a power action did not go out (or, for [`Refusal::Failed`], why the
/// one call that went out did not land). Every variant is a promise that
/// nothing reached logind twice: the action is issued at most once, and a
/// refusal before the call means it was never issued at all.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refusal {
    /// The verb names no action this compositor offers.
    UnknownAction(String),
    /// Another action is already with the worker.
    AlreadyInFlight,
    /// No worker to hand the action to — none started, or the one there was
    /// is gone. The next action respawns it.
    Unavailable,
    /// logind's capability probe did not say yes (or challenge) to this
    /// action: the action was never issued.
    NotPermitted,
    /// The logind call was made once and failed. Never retried.
    Failed(String),
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownAction(verb) => write!(f, "no such power action {verb:?}"),
            Self::AlreadyInFlight => write!(f, "a power action is already in flight"),
            Self::Unavailable => write!(f, "the power worker is unavailable"),
            Self::NotPermitted => write!(f, "logind will not permit that action"),
            Self::Failed(error) => write!(f, "the power action failed: {error}"),
        }
    }
}

impl std::error::Error for Refusal {}

/// Probe logind's capability for `action`, then issue it exactly once.
///
/// The two closures are the bus and nothing else: `probe` is the `Can*` call
/// and `issue` the action call, each returning the error text the worker
/// logs. Splitting them this way is what lets the refusal rules be tested
/// with a mock bus — an affirmative answer issues once, every other answer,
/// and a probe that errors (the missing-connection case), issues never, and
/// a failed issue is reported once and never retried.
fn perform<E>(
    action: Action,
    mut probe: impl FnMut(&str) -> Result<String, E>,
    mut issue: impl FnMut(&str) -> Result<(), E>,
) -> Result<(), Refusal>
where
    E: fmt::Display,
{
    let answer = probe(action.can_method()).map_err(|_| Refusal::Unavailable)?;
    if !matches!(answer.as_str(), "yes" | "challenge") {
        return Err(Refusal::NotPermitted);
    }
    issue(action.method()).map_err(|e| Refusal::Failed(e.to_string()))
}

/// How long one property read may take before the worker keeps what it had.
///
/// The blocking zbus calls take no deadline of their own, so one wedged daemon
/// used to park the worker for good: a lid that never blanks and a battery
/// percentage frozen where it was. Four seconds is the same order as the tray's
/// item timeout and long enough for an honest bus.
const READ_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(4);

/// How long any single call on the connection may run.
///
/// What collects a thread [`crate::dbus_util::with_deadline`] walked away
/// from: the worker gives up at [`READ_TIMEOUT`], but the thread handed the
/// proxy keeps trying until zbus gives up. Without this bound the thread is
/// abandoned forever, and a session with a wedged daemon accumulates them.
const CALL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);

/// How long the sleep watch waits for the compositor to say the lock is up
/// before it lets the machine sleep anyway. Under logind's own
/// `InhibitDelayMaxSec` (five seconds by default), because a wedged compositor
/// must not hold a lid closed forever: a sleep that never happens is worse
/// than one that lands unlocked, and the inhibitor is a courtesy to the lock,
/// not a veto over the machine.
const SLEEP_LOCK_ACK: std::time::Duration = std::time::Duration::from_secs(3);

/// The sleep watch's feed. Names its sender for the same reason every rule in
/// [`FEEDS`] does: a forged `PrepareForSleep` from any peer on the system bus
/// would otherwise lock the session whenever somebody said so.
const SLEEP_FEED: &str = "type='signal',sender='org.freedesktop.login1',\
     interface='org.freedesktop.login1.Manager',member='PrepareForSleep'";

/// One signal feed, and what it is called in the log.
///
/// Every rule names its sender. The two power-profiles rules used to match on
/// path and interface alone, which let any peer on the system bus forge a
/// `PropertiesChanged` at those paths; each forged message queued a refresh
/// from a worker that had to answer it.
const FEEDS: [(&str, &str); 3] = [
    (
        "type='signal',interface='org.freedesktop.DBus.Properties',\
         sender='org.freedesktop.UPower'",
        "UPower",
    ),
    (
        "type='signal',interface='org.freedesktop.DBus.Properties',\
         path='/org/freedesktop/UPower/PowerProfiles',\
         sender='org.freedesktop.UPower.PowerProfiles'",
        "the power-profiles daemon",
    ),
    (
        "type='signal',interface='org.freedesktop.DBus.Properties',\
         path='/net/hadess/PowerProfiles',\
         sender='net.hadess.PowerProfiles'",
        "the legacy power-profiles name",
    ),
];

/// Whether a refresh is already queued, so a signal burst is one refresh.
///
/// A properties signal can arrive in a flood — a daemon that flaps, a peer that
/// forges one per message — and each refresh is a handful of blocking property
/// reads. The flag is what keeps the channel from growing one command per
/// message while the worker is inside the previous read.
static POWER_REFRESH_PENDING: AtomicBool = AtomicBool::new(false);

/// Note a signal, coalescing a burst into one queued refresh.
fn note_refresh(commands: &mpsc::Sender<Command>) {
    if !POWER_REFRESH_PENDING.swap(true, Ordering::AcqRel) {
        let _ = commands.send(Command::Refresh);
    }
}

/// Note that one of the worker's signal feeds ended so the worker stops and
/// the compositor can respawn it on a fresh connection.
fn note_feed_ended(commands: &mpsc::Sender<Command>) {
    let _ = commands.send(Command::StreamEnded);
}

fn stream_ended(command: &Command) -> bool {
    matches!(command, Command::StreamEnded)
}

fn worth_respawning(command: &Command) -> bool {
    matches!(
        command,
        Command::Enable(true) | Command::SetProfile(_) | Command::Action(_)
    )
}

enum Command {
    Refresh,
    Enable(bool),
    SetProfile(String),
    Action(Action),
    /// A signal feed ended: the bus connection is gone, so stop the worker
    /// rather than answering future commands over a dead connection.
    StreamEnded,
    /// Not work: the compositor's liveness probe. A `mpsc` send is the only
    /// question a `Sender` answers about a dropped receiver, and the one
    /// moment the compositor has to ask is while an action is in flight —
    /// when a real command would be a second power action. The worker drops
    /// it on the floor.
    Ping,
}

fn start(
    events: smithay::reexports::calloop::channel::Sender<Message>,
) -> anyhow::Result<(mpsc::Sender<Command>, Arc<AtomicBool>)> {
    let (commands, inbox) = mpsc::channel();
    let alive = Arc::new(AtomicBool::new(true));
    let worker_reported = alive.clone();
    // The thread comes up first and the bus is met inside it. `start` runs on
    // the compositor's thread, reached from the control-socket dispatch for
    // suspend, reboot and power off, and a synchronous connect to a wedged
    // dbus-daemon would freeze the desktop at the very moment somebody asked
    // it to go away. Commands queue while the connection is being made; a
    // failure is logged by the one thread that cares, and the next action
    // respawns the worker.
    std::thread::Builder::new()
        .name("power".to_owned())
        .spawn({
            let commands = commands.clone();
            move || {
                // Falling off the end of this closure is this worker's death:
                // the compositor reads this to free an in-flight gate whose
                // completion will never arrive (a bus failure at startup must
                // not bar power actions for the session).
                let _report = WorkerAlive(worker_reported);
                let connection = match crate::dbus::sync::connection::Builder::system()
                    .method_timeout(CALL_TIMEOUT)
                    .build_blocking()
                {
                    Ok(connection) => connection,
                    Err(e) => {
                        tracing::warn!("power: the system bus is unavailable: {e:#}");
                        let _ = events.send(Message::WorkerEnded);
                        return;
                    }
                };

                // UPower's properties, the DisplayDevice's, and the profiles
                // daemon's, all through the same signal. Over-receiving is a
                // refresh; missing one is a lid that never blanks. A feed that
                // cannot be set up costs its signals only — suspend and profile
                // switches are answered without any of them.
                for (rule, what) in FEEDS {
                    if let Err(e) = crate::dbus_util::pump(
                        connection.clone(),
                        commands.clone(),
                        "power-signals",
                        rule.to_owned(),
                        |_, commands| note_refresh(commands),
                        note_feed_ended,
                    ) {
                        tracing::warn!("power: no signal feed from {what}: {e}");
                    }
                }

                Worker::new(connection, events).run(&inbox);
            }
        })?;
    Ok((commands, alive))
}

/// Sets the worker's liveness flag false when dropped. See [`start`].
struct WorkerAlive(Arc<AtomicBool>);

impl Drop for WorkerAlive {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

struct Worker {
    connection: crate::dbus::sync::Connection,
    events: smithay::reexports::calloop::channel::Sender<Message>,
    last: PowerSnapshot,
    enabled: bool,
}

impl Worker {
    fn new(
        connection: crate::dbus::sync::Connection,
        events: smithay::reexports::calloop::channel::Sender<Message>,
    ) -> Self {
        Self {
            connection,
            events,
            last: PowerSnapshot::default(),
            enabled: false,
        }
    }

    fn run(mut self, inbox: &mpsc::Receiver<Command>) {
        while let Ok(command) = inbox.recv() {
            if stream_ended(&command) {
                tracing::warn!(
                    "power: the bus connection is gone; the next request restarts the worker"
                );
                let _ = self.events.send(Message::WorkerEnded);
                return;
            }
            match command {
                Command::Enable(enabled) => {
                    self.enabled = enabled;
                    if enabled {
                        // A signal that arrived while the worker was off queued
                        // one Refresh, which the disabled arm below swallowed,
                        // and left the coalescing bit set. Clearing it here is
                        // what stops that stale bit from silencing every later
                        // signal for the session.
                        POWER_REFRESH_PENDING.store(false, Ordering::Release);
                        self.refresh();
                    } else {
                        self.last = PowerSnapshot::default();
                        let _ = self
                            .events
                            .send(Message::Snapshot(PowerSnapshot::default()));
                    }
                }
                // One-shot power actions are answered whether or not the periodic
                // snapshot is wanted: the setup that would otherwise keep the
                // worker off — no battery widget and a lid policy of ignore — is
                // exactly the one that still has to be able to turn the machine
                // off. `ActionDone` goes back either way (dealt with, or refused
                // on this thread): it is what frees the compositor's gate, and a
                // refusal that left the gate set would bar every later action.
                Command::Action(action) => {
                    self.perform(action);
                    let _ = self.events.send(Message::ActionDone);
                }
                // A profile switch is in the same company: it arrives from the
                // bar's menu, which exists without a battery widget, and a
                // request that fell into the disabled arm below would be
                // swallowed without a word.
                Command::SetProfile(profile) => self.set_profile(&profile),
                // Before the disabled arm: the coalescing bit has to come back
                // down even while the widget is off, or the first signal after
                // it is enabled would be the last one ever queued.
                Command::Refresh => {
                    POWER_REFRESH_PENDING.store(false, Ordering::Release);
                    if self.enabled {
                        self.refresh();
                    }
                }
                // Handled before the match above; kept for exhaustiveness.
                Command::StreamEnded => {}
                // Only its arrival matters: it is how the compositor learns
                // this queue still has a reader.
                Command::Ping => {}
            }
        }
    }

    fn refresh(&mut self) {
        let snapshot = self.read();
        if snapshot == self.last {
            return;
        }
        self.last = snapshot.clone();
        let _ = self.events.send(Message::Snapshot(snapshot));
    }

    /// Ask UPower what it knows, under one deadline.
    ///
    /// The blocking property calls take no deadline of their own, and a wedged
    /// daemon used to park this worker for the session. The read runs on a
    /// throwaway thread and this one gives up at [`READ_TIMEOUT`], keeping the
    /// last snapshot rather than inventing an empty one: a wrong percentage is
    /// worse than a stale one.
    fn read(&self) -> PowerSnapshot {
        let connection = self.connection.clone();
        let answered = crate::dbus_util::with_deadline(READ_TIMEOUT, "power-read", move || {
            read_snapshot(&connection)
        });
        match answered {
            Deadline::Answered(snapshot) => snapshot,
            Deadline::Expired => {
                tracing::warn!(
                    "power: the bus did not answer within {READ_TIMEOUT:?}; keeping the last snapshot"
                );
                self.last.clone()
            }
            Deadline::Unspawned(error) => {
                tracing::warn!(
                    "power: the bus could not be asked: no deadline thread: {error}; keeping the last snapshot"
                );
                self.last.clone()
            }
        }
    }

    fn set_profile(&self, profile: &str) {
        // Named rather than passed through: this is a string from a page.
        // The daemon accepts more than these three, but a bar has no business
        // inventing one — only switching to a name it was already told.
        if !self.last.profiles.iter().any(|p| p == profile)
            && !matches!(profile, "power-saver" | "balanced" | "performance")
        {
            tracing::debug!("power: no such profile {profile:?}");
            return;
        }
        let proxy = self
            .proxy(
                "org.freedesktop.UPower.PowerProfiles",
                "/org/freedesktop/UPower/PowerProfiles",
                "org.freedesktop.UPower.PowerProfiles",
            )
            .or_else(|| {
                self.proxy(
                    "net.hadess.PowerProfiles",
                    "/net/hadess/PowerProfiles",
                    "net.hadess.PowerProfiles",
                )
            });
        let Some(proxy) = proxy else {
            tracing::warn!("power: no power-profiles daemon");
            return;
        };
        if let Err(e) = proxy.put_property("ActiveProfile", profile) {
            tracing::debug!("power: setting profile {profile:?} failed: {e}");
        }
    }

    /// Probe logind, then issue the action once. See [`perform`].
    fn perform(&self, action: Action) {
        match perform(
            action,
            |method| self.call_string("org.freedesktop.login1", method),
            |method| self.call_unit("org.freedesktop.login1", method),
        ) {
            Ok(()) => {}
            Err(Refusal::Unavailable) => {
                tracing::warn!("power: logind is unavailable; cannot {}", action.verb());
            }
            Err(Refusal::NotPermitted) => {
                tracing::warn!(
                    "power: logind will not permit {}; not issued",
                    action.verb()
                );
            }
            Err(other) => {
                tracing::warn!("power: {other}");
            }
        }
    }

    /// A `Can*` probe: logind's answer string (`yes`, `no`, `challenge`).
    ///
    /// The proxy is built per call, as it was for every action here, so a
    /// missing logind is an error from either the proxy or the call — both
    /// arrive as the `Err` [`perform`] reads as unavailable.
    fn call_string(&self, destination: &str, method: &str) -> Result<String, String> {
        let proxy = self
            .proxy(
                destination,
                "/org/freedesktop/login1",
                "org.freedesktop.login1.Manager",
            )
            .ok_or_else(|| "no logind proxy".to_owned())?;
        proxy
            .method::<(), String>(method, &())
            .map_err(|e| e.to_string())
    }

    /// One action call: `(false,)` — "not interactive", as before: a lid
    /// close and a menu row are both not a prompt.
    fn call_unit(&self, destination: &str, method: &str) -> Result<(), String> {
        let proxy = self
            .proxy(
                destination,
                "/org/freedesktop/login1",
                "org.freedesktop.login1.Manager",
            )
            .ok_or_else(|| "no logind proxy".to_owned())?;
        proxy
            .method::<(bool,), ()>(method, &(false,))
            .map_err(|e| e.to_string())
    }

    fn proxy(
        &self,
        destination: &str,
        path: &str,
        interface: &str,
    ) -> Option<crate::dbus::sync::Proxy<'static>> {
        proxy(&self.connection, destination, path, interface)
    }
}

/// A proxy onto one bus object, with property caching off.
///
/// Free rather than a method because [`read_snapshot`] runs on the throwaway
/// thread [`crate::dbus_util::with_deadline`] hands it, where there is a
/// connection and no worker.
fn proxy(
    connection: &crate::dbus::sync::Connection,
    destination: &str,
    path: &str,
    interface: &str,
) -> Option<crate::dbus::sync::Proxy<'static>> {
    crate::dbus::sync::proxy::Builder::new(connection)
        .destination(destination.to_owned())
        .path(path.to_owned())
        .interface(interface.to_owned())
        .cache_properties(zbus::proxy::CacheProperties::No)
        .build_blocking()
        .ok()
}

/// Watch logind for suspend, and lock the session before it lands.
///
/// Always on, unlike the UPower worker: the desktop that has no battery
/// widget and a lid policy of ignore is exactly the machine whose worker
/// never starts, and it still suspends from the power menu. The watch is a
/// thread of its own so the worker's lifecycle stays the widget's question.
///
/// The ordering is the whole point. `PrepareForSleep(true)` is emitted and
/// logind proceeds to sleep once its delay inhibitors let go — a listener
/// that only locks on the signal is racing the kernel's freeze, and the
/// resume can land before the lock does. So the watch holds a `delay`
/// inhibitor for `sleep` from the start: logind waits for it (up to
/// `InhibitDelayMaxSec`), the compositor locks and answers the ack, and only
/// then does the watch drop the fd and let the machine go down. On the way
/// back up (`PrepareForSleep(false)`) the inhibitor is taken again, ready for
/// the next suspend.
///
/// Only the session's own compositor runs this — the caller gates on the DRM
/// backend, the same rule the tray and the notification daemon follow. A
/// nested or headless instance is a client of the session around it, and an
/// inhibitor held by a leftover test would delay the desktop's own suspend.
/// Minimum and maximum reconnect backoff for `watch_sleep` when the system bus
/// connection or `PrepareForSleep` feed drops.
const SLEEP_BACKOFF_MIN: std::time::Duration = std::time::Duration::from_secs(1);
const SLEEP_BACKOFF_MAX: std::time::Duration = std::time::Duration::from_secs(30);

/// Short bounded retries when (re-)taking the logind sleep delay inhibitor
/// after connect or resume, so a briefly restarting logind does not cost the
/// session its pre-sleep lock.
const INHIBITOR_BACKOFFS: [std::time::Duration; 3] = [
    std::time::Duration::from_millis(250),
    std::time::Duration::from_millis(500),
    std::time::Duration::from_secs(1),
];

fn next_backoff(current: std::time::Duration) -> std::time::Duration {
    current.saturating_mul(2).min(SLEEP_BACKOFF_MAX)
}

fn retry_inhibitor<T>(
    backoffs: &[std::time::Duration],
    mut attempt: impl FnMut() -> Option<T>,
    mut sleep: impl FnMut(std::time::Duration),
) -> Option<T> {
    if let Some(fd) = attempt() {
        return Some(fd);
    }
    for &delay in backoffs {
        sleep(delay);
        if let Some(fd) = attempt() {
            return Some(fd);
        }
    }
    None
}

fn take_sleep_inhibitor_with_backoff(
    connection: &crate::dbus::sync::Connection,
) -> Option<zbus::OwnedFd> {
    retry_inhibitor(
        &INHIBITOR_BACKOFFS,
        || take_sleep_inhibitor(connection),
        std::thread::sleep,
    )
}

pub fn watch_sleep(events: smithay::reexports::calloop::channel::Sender<Message>) {
    let spawned = std::thread::Builder::new()
        .name("sleep-lock".to_owned())
        .spawn(move || {
            let parsed = match zbus::MatchRule::try_from(SLEEP_FEED) {
                Ok(parsed) => parsed.to_owned(),
                Err(e) => {
                    tracing::warn!("sleep: unreadable match rule {SLEEP_FEED:?}: {e}");
                    return;
                }
            };
            let mut backoff = SLEEP_BACKOFF_MIN;
            loop {
                let connection = match crate::dbus_util::with_deadline(
                    READ_TIMEOUT,
                    "sleep-connect",
                    || {
                        crate::dbus::sync::connection::Builder::system()
                            .method_timeout(CALL_TIMEOUT)
                            .build_blocking()
                    },
                ) {
                    Deadline::Answered(Ok(connection)) => connection,
                    Deadline::Answered(Err(e)) => {
                        tracing::warn!(
                            "sleep: the system bus is unavailable ({e:#}); retrying in {backoff:?}"
                        );
                        std::thread::sleep(backoff);
                        backoff = next_backoff(backoff);
                        continue;
                    }
                    Deadline::Expired => {
                        tracing::warn!(
                            "sleep: the system bus did not answer within {READ_TIMEOUT:?}; retrying in {backoff:?}"
                        );
                        std::thread::sleep(backoff);
                        backoff = next_backoff(backoff);
                        continue;
                    }
                    Deadline::Unspawned(error) => {
                        tracing::warn!(
                            "sleep: could not connect (no deadline thread: {error}); retrying in {backoff:?}"
                        );
                        std::thread::sleep(backoff);
                        backoff = next_backoff(backoff);
                        continue;
                    }
                };

                let messages = match crate::dbus::sync::MessageIterator::for_match_rule(
                    parsed.clone(),
                    &connection,
                    None,
                ) {
                    Ok(messages) => messages,
                    Err(e) => {
                        tracing::warn!(
                            "sleep: could not subscribe to PrepareForSleep ({e}); retrying in {backoff:?}"
                        );
                        std::thread::sleep(backoff);
                        backoff = next_backoff(backoff);
                        continue;
                    }
                };

                let mut inhibitor = take_sleep_inhibitor_with_backoff(&connection);
                let connected_at = std::time::Instant::now();
                let mut saw_message = false;

                crate::dbus_util::drive(
                    "sleep-lock",
                    messages,
                    |message| {
                        saw_message = true;
                        let Ok(active) = message.body().deserialize::<bool>() else {
                            return;
                        };
                        if active {
                            let (ack, answer) = mpsc::channel();
                            if events.send(Message::PrepareForSleep { ack }).is_ok() {
                                // A timeout means the compositor never answered — wedged,
                                // or gone. Let go anyway; holding longer only delays the
                                // sleep past the point of the lock.
                                let _ = answer.recv_timeout(SLEEP_LOCK_ACK);
                            }
                            // Closing the fd is what lets logind proceed; the hold
                            // itself is the value, so the drop is said out loud.
                            drop(inhibitor.take());
                        } else {
                            inhibitor = take_sleep_inhibitor_with_backoff(&connection);
                        }
                    },
                    || {},
                );

                drop(inhibitor);
                if saw_message || connected_at.elapsed() >= SLEEP_BACKOFF_MAX {
                    backoff = SLEEP_BACKOFF_MIN;
                }
                tracing::warn!("sleep: PrepareForSleep feed ended; reconnecting in {backoff:?}");
                std::thread::sleep(backoff);
                backoff = next_backoff(backoff);
            }
        });
    if let Err(e) = spawned {
        tracing::warn!("sleep: the watch thread did not start: {e}");
    }
}

/// Hold logind's `sleep` delay inhibitor: an fd whose closing is what lets a
/// suspend proceed. `None` when logind will not give one — the watch still
/// locks on the signal then, but the lock races the freeze instead of
/// preceding it, which is the best a machine without logind can do.
fn take_sleep_inhibitor(connection: &crate::dbus::sync::Connection) -> Option<zbus::OwnedFd> {
    let proxy = proxy(
        connection,
        "org.freedesktop.login1",
        "/org/freedesktop/login1",
        "org.freedesktop.login1.Manager",
    )?;
    match proxy.method::<(String, String, String, String), zbus::OwnedFd>(
        "Inhibit",
        &(
            "sleep".to_owned(),
            "Viewport".to_owned(),
            "Lock the session before suspend".to_owned(),
            "delay".to_owned(),
        ),
    ) {
        Ok(fd) => Some(fd),
        Err(e) => {
            tracing::warn!(
                "sleep: no logind inhibitor ({e}); locking on PrepareForSleep is best-effort"
            );
            None
        }
    }
}

fn battery_state(state: u32) -> &'static str {
    match state {
        1 | 5 => "charging",
        2 | 6 => "discharging",
        3 => "empty",
        4 => "full",
        _ => "unknown",
    }
}

fn read_snapshot(connection: &crate::dbus::sync::Connection) -> PowerSnapshot {
    let manager = proxy(
        connection,
        "org.freedesktop.UPower",
        "/org/freedesktop/UPower",
        "org.freedesktop.UPower",
    );
    let device = proxy(
        connection,
        "org.freedesktop.UPower",
        "/org/freedesktop/UPower/devices/DisplayDevice",
        "org.freedesktop.UPower.Device",
    );

    let on_battery = manager
        .as_ref()
        .and_then(|p| p.property::<bool>("OnBattery").ok())
        .unwrap_or(false);
    let lid_closed = manager
        .as_ref()
        .and_then(|p| p.property::<bool>("LidIsClosed").ok())
        .unwrap_or(false);

    let mut batteries = Vec::new();
    if let Some(device) = device.as_ref() {
        let present = device.property::<bool>("IsPresent").unwrap_or(true);
        if present {
            let percentage = device.property::<f64>("Percentage").unwrap_or(-1.0);
            if percentage >= 0.0 {
                let state = device.property::<u32>("State").unwrap_or(0);
                let time_to_empty = device.property::<i64>("TimeToEmpty").ok();
                let time_to_full = device.property::<i64>("TimeToFull").ok();
                batteries.push(PowerBattery {
                    percentage,
                    state: battery_state(state).to_owned(),
                    time_to_empty: time_to_empty.filter(|t| *t > 0),
                    time_to_full: time_to_full.filter(|t| *t > 0),
                });
            }
        }
    }

    let (profile, profiles) = profiles(connection);
    PowerSnapshot {
        batteries,
        on_battery,
        lid_closed,
        profile,
        profiles,
    }
}

fn profiles(connection: &crate::dbus::sync::Connection) -> (Option<String>, Vec<String>) {
    let proxy = proxy(
        connection,
        "org.freedesktop.UPower.PowerProfiles",
        "/org/freedesktop/UPower/PowerProfiles",
        "org.freedesktop.UPower.PowerProfiles",
    )
    .or_else(|| {
        proxy(
            connection,
            "net.hadess.PowerProfiles",
            "/net/hadess/PowerProfiles",
            "net.hadess.PowerProfiles",
        )
    });
    let Some(proxy) = proxy else {
        return (None, Vec::new());
    };
    let profile = proxy.property::<String>("ActiveProfile").ok();
    let rows: Vec<HashMap<String, zbus::OwnedVariant>> =
        proxy.property("Profiles").unwrap_or_default();
    let profiles = rows
        .iter()
        .filter_map(|row| {
            row.get("Profile")
                .and_then(|value| <&str>::try_from(value).ok())
                .map(str::to_owned)
        })
        .collect();
    (profile, profiles)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    /// Drain a worker's queue and count the power actions in it. The
    /// compositor's liveness pings land in the same queue ([`Command::Ping`]);
    /// they are not work, and only actions reach logind.
    fn actions_in(inbox: &mpsc::Receiver<Command>) -> usize {
        let mut actions = 0;
        while let Ok(command) = inbox.try_recv() {
            if matches!(command, Command::Action(_)) {
                actions += 1;
            }
        }
        actions
    }

    #[test]
    fn lid_names() {
        assert_eq!(LidAction::parse("ignore"), Some(LidAction::Ignore));
        assert_eq!(LidAction::parse("lock"), Some(LidAction::Lock));
        assert_eq!(LidAction::parse("blank"), Some(LidAction::Blank));
        assert_eq!(LidAction::parse("suspend"), Some(LidAction::Suspend));
        assert_eq!(LidAction::parse("sleep"), None);
        assert_eq!(LidAction::parse(""), None);
    }

    #[test]
    fn absent_lid_follows_the_locker() {
        assert_eq!(LidAction::default_for(true), LidAction::Lock);
        assert_eq!(LidAction::default_for(false), LidAction::Blank);
    }

    /// Both profile rules used to match on path and interface alone, so any
    /// peer on the system bus could forge a `PropertiesChanged` at those paths
    /// and have the worker refresh once per message.
    #[test]
    fn every_signal_feed_names_the_sender_it_trusts() {
        assert!(
            FEEDS[0].0.contains("sender='org.freedesktop.UPower'"),
            "{}",
            FEEDS[0].0
        );
        assert!(
            FEEDS[1]
                .0
                .contains("sender='org.freedesktop.UPower.PowerProfiles'"),
            "{}",
            FEEDS[1].0
        );
        assert!(
            FEEDS[2].0.contains("sender='net.hadess.PowerProfiles'"),
            "{}",
            FEEDS[2].0
        );
    }

    /// One command per burst, however many signals arrive while the worker is
    /// inside the previous read.
    #[test]
    fn a_signal_burst_queues_one_refresh() {
        let (commands, inbox) = mpsc::channel();
        POWER_REFRESH_PENDING.store(false, Ordering::Release);
        note_refresh(&commands);
        note_refresh(&commands);
        note_refresh(&commands);
        assert!(matches!(inbox.try_recv(), Ok(Command::Refresh)));
        assert!(inbox.try_recv().is_err(), "the burst must coalesce");
        // The worker clears the bit when it takes the command; the next burst
        // must be seen again.
        POWER_REFRESH_PENDING.store(false, Ordering::Release);
        note_refresh(&commands);
        assert!(matches!(inbox.try_recv(), Ok(Command::Refresh)));
    }

    #[test]
    fn battery_states_are_the_names_the_bar_draws() {
        assert_eq!(battery_state(1), "charging");
        assert_eq!(battery_state(2), "discharging");
        assert_eq!(battery_state(4), "full");
        assert_eq!(battery_state(0), "unknown");
    }

    /// A forged PrepareForSleep from any peer would lock the session at will;
    /// the rule must trust logind's name alone, the same as the power feeds.
    #[test]
    fn the_sleep_feed_names_the_sender_it_trusts() {
        assert!(
            SLEEP_FEED.contains("sender='org.freedesktop.login1'"),
            "{SLEEP_FEED}"
        );
        assert!(
            SLEEP_FEED.contains("member='PrepareForSleep'"),
            "{SLEEP_FEED}"
        );
    }

    /// The one decision everything else is built on: the typed verbs, and
    /// nothing else. A wrong-case or padded string is a refusal, not a
    /// case-folded guess, because the string comes from a page.
    #[test]
    fn only_the_three_verbs_parse() {
        assert_eq!(Action::parse("suspend"), Some(Action::Suspend));
        assert_eq!(Action::parse("reboot"), Some(Action::Reboot));
        assert_eq!(Action::parse("poweroff"), Some(Action::Poweroff));
        for bad in [
            "Suspend",
            "SUSPEND",
            " suspend",
            "suspend ",
            "hibernate",
            "quit",
            "power-off",
            "power off",
            "",
        ] {
            assert_eq!(Action::parse(bad), None, "{bad:?}");
        }
    }

    /// And each verb names exactly the logind method, and the `Can*` probe
    /// that gates it, that `perform` is allowed to call — so the allowlist
    /// in `apply` and the bus calls here cannot drift apart.
    #[test]
    fn each_verb_names_its_logind_method_and_probe() {
        assert_eq!(Action::Suspend.method(), "Suspend");
        assert_eq!(Action::Suspend.can_method(), "CanSuspend");
        assert_eq!(Action::Suspend.verb(), "suspend");
        assert_eq!(Action::Reboot.method(), "Reboot");
        assert_eq!(Action::Reboot.can_method(), "CanReboot");
        assert_eq!(Action::Reboot.verb(), "reboot");
        assert_eq!(Action::Poweroff.method(), "PowerOff");
        assert_eq!(Action::Poweroff.can_method(), "CanPowerOff");
        assert_eq!(Action::Poweroff.verb(), "poweroff");
    }

    /// Only an affirmative `yes` (or `challenge`, which logind still ends
    /// with the action being offered) from the matching probe lets the
    /// call go out — and it goes out exactly once, with `false`.
    #[test]
    fn an_affirmative_capability_lets_the_action_through_once() {
        for (action, answer) in [
            (Action::Suspend, "yes"),
            (Action::Suspend, "challenge"),
            (Action::Reboot, "yes"),
            (Action::Poweroff, "challenge"),
        ] {
            let calls = Cell::new(0u32);
            let result = perform(
                action,
                |_| Ok(answer.to_owned()),
                |method| {
                    calls.set(calls.get() + 1);
                    assert_eq!(method, action.method());
                    Ok::<(), String>(())
                },
            );
            assert_eq!(result, Ok(()), "{action:?} {answer:?}");
            assert_eq!(calls.get(), 1, "the action must be issued once");
        }
    }

    /// `no`, an empty or unknown string, and a probe that errors all keep
    /// the action off the bus. Each of these used to be a real logind call
    /// made without asking.
    #[test]
    fn a_denied_capability_keeps_the_action_off_the_bus() {
        for answer in ["no", "", "YES", "Yes", "maybe", "challenge "] {
            let called = Cell::new(false);
            let result = perform(
                Action::Suspend,
                |_| Ok(answer.to_owned()),
                |_| {
                    called.set(true);
                    Ok::<(), String>(())
                },
            );
            assert_eq!(result, Err(Refusal::NotPermitted), "{answer:?}");
            assert!(!called.get(), "{answer:?} must not reach logind");
        }
    }

    /// The probe answering nothing is the missing-connection case: the
    /// refusal is `Unavailable`, and the action is never issued.
    #[test]
    fn a_missing_logind_is_unavailable_and_never_issued() {
        for probe in [
            Ok("no".to_owned()),
            Err("no bus".to_owned()),
            Err("denied".to_owned()),
        ] {
            let called = Cell::new(false);
            let result = perform(
                Action::Reboot,
                |_| probe.clone(),
                |_| {
                    called.set(true);
                    Ok::<(), String>(())
                },
            );
            assert_eq!(
                result,
                Err(if probe.is_ok() {
                    Refusal::NotPermitted
                } else {
                    Refusal::Unavailable
                })
            );
            assert!(!called.get());
        }
    }

    /// A logind call that fails is reported once and never retried: a
    /// refusal is a promise that nothing reaches the bus twice.
    #[test]
    fn a_failed_logind_call_is_not_retried() {
        let attempts = Cell::new(0u32);
        let result = perform(
            Action::Suspend,
            |_| Ok("yes".to_owned()),
            |_| {
                attempts.set(attempts.get() + 1);
                Err("denied".to_owned())
            },
        );
        assert_eq!(result, Err(Refusal::Failed("denied".to_owned())));
        assert_eq!(attempts.get(), 1);
    }

    /// The probe is the verb's own `Can*` method: a `Suspend` that logind
    /// only offers as `CanReboot` says nothing about suspending.
    #[test]
    fn the_probe_is_the_verbs_own_can_method() {
        let probed = std::cell::RefCell::new(String::new());
        let _ = perform(
            Action::Poweroff,
            |method| {
                *probed.borrow_mut() = method.to_owned();
                Ok("yes".to_owned())
            },
            |_| Ok::<(), String>(()),
        );
        assert_eq!(probed.borrow().as_str(), "CanPowerOff");
    }

    /// An unknown verb is refused before anything is queued, and saying so
    /// does not spend the one in-flight slot.
    #[test]
    fn an_unknown_verb_is_refused_without_spending_the_slot() {
        let (commands, inbox) = mpsc::channel();
        let mut power = Power {
            worker: Some(commands),
            action_in_flight: false,
            ..Power::default()
        };
        for verb in ["hibernate", "Suspend", "suspend ", "", "quit"] {
            assert_eq!(
                power.act(verb),
                Err(Refusal::UnknownAction(verb.to_owned())),
                "{verb:?}"
            );
            assert!(inbox.try_recv().is_err(), "nothing may queue");
        }
        assert_eq!(power.act("suspend"), Ok(()));
        assert!(matches!(inbox.recv(), Ok(Command::Action(_))));
    }

    /// A second action while the first is in flight — the same verb or a
    /// different one — is refused rather than queued behind it: logind
    /// would see both.
    #[test]
    fn a_second_action_while_one_is_in_flight_is_refused() {
        let (commands, inbox) = mpsc::channel();
        let alive = Arc::new(AtomicBool::new(true));
        let mut power = Power {
            worker: Some(commands),
            worker_alive: Some(alive),
            action_in_flight: false,
            ..Power::default()
        };
        assert_eq!(power.act("suspend"), Ok(()));
        for verb in ["suspend", "reboot", "poweroff"] {
            assert_eq!(power.act(verb), Err(Refusal::AlreadyInFlight), "{verb}");
        }
        assert!(matches!(inbox.recv(), Ok(Command::Action(_))));
        assert_eq!(actions_in(&inbox), 0, "exactly one action queued");

        // The worker finishing the call frees the gate.
        power.complete_action();
        assert_eq!(power.act("reboot"), Ok(()));
        assert!(matches!(inbox.recv(), Ok(Command::Action(_))));
    }

    /// With no worker at all, the action is refused as unavailable — twice —
    /// rather than vanishing into a channel nobody reads.
    #[test]
    fn without_a_worker_an_action_is_unavailable() {
        let mut power = Power::default();
        assert_eq!(power.act("suspend"), Err(Refusal::Unavailable));
        assert_eq!(power.act("reboot"), Err(Refusal::Unavailable));
        assert!(power.worker.is_none());
    }

    /// A dead worker frees its handle and the gate with it: a send into a
    /// closed channel must not leave the in-flight bit set for the rest of
    /// the session.
    #[test]
    fn a_dead_worker_frees_the_gate_and_the_handle() {
        let (commands, inbox) = mpsc::channel();
        let alive = Arc::new(AtomicBool::new(true));
        let mut power = Power {
            worker: Some(commands),
            worker_alive: Some(alive),
            action_in_flight: false,
            ..Power::default()
        };
        assert_eq!(power.act("poweroff"), Ok(()));
        assert!(matches!(inbox.recv(), Ok(Command::Action(_))));
        drop(inbox);
        // The bit is still set — the worker never ran its completion. The
        // refused send must clear both, so the next action can respawn.
        assert!(power.action_in_flight);
        assert_eq!(power.act("reboot"), Err(Refusal::Unavailable));
        assert!(power.worker.is_none());
        assert!(!power.action_in_flight);
    }

    /// The convenience methods share the gate with `act`: a lid close that
    /// fires while a menu poweroff is in flight must not become a second
    /// logind call.
    #[test]
    fn the_named_verbs_share_the_gate() {
        let (commands, inbox) = mpsc::channel();
        let alive = Arc::new(AtomicBool::new(true));
        let mut power = Power {
            worker: Some(commands),
            worker_alive: Some(alive),
            action_in_flight: false,
            ..Power::default()
        };
        assert_eq!(power.suspend(), Ok(()));
        assert_eq!(power.reboot(), Err(Refusal::AlreadyInFlight));
        assert_eq!(power.poweroff(), Err(Refusal::AlreadyInFlight));
        assert!(matches!(inbox.recv(), Ok(Command::Action(_))));
        assert_eq!(actions_in(&inbox), 0, "no action queued behind the first");
    }

    /// A worker that died before its completion arrived frees the gate on
    /// the next action rather than barring it: the completion message is
    /// gone with the thread, and the liveness flag is the only witness.
    #[test]
    fn a_worker_that_dies_mid_action_frees_the_gate() {
        let (commands, inbox) = mpsc::channel();
        let alive = Arc::new(AtomicBool::new(true));
        let mut power = Power {
            worker: Some(commands),
            worker_alive: Some(alive.clone()),
            action_in_flight: false,
            ..Power::default()
        };
        assert_eq!(power.act("suspend"), Ok(()));
        assert!(matches!(inbox.recv(), Ok(Command::Action(_))));
        alive.store(false, Ordering::Release);
        // No events channel is attached, so the respawn cannot happen and
        // the action is unavailable — but the stale gate must not have
        // answered AlreadyInFlight, and it must be clear afterwards.
        assert_eq!(power.act("reboot"), Err(Refusal::Unavailable));
        assert!(power.worker.is_none());
        assert!(!power.action_in_flight);
    }

    #[test]
    fn stream_ended_signal_stops_and_clears_worker_state() {
        let (commands, inbox) = mpsc::channel();
        note_feed_ended(&commands);
        let command = inbox.recv().expect("StreamEnded queued");
        assert!(stream_ended(&command));
        assert!(!stream_ended(&Command::Refresh));
        assert!(!stream_ended(&Command::Ping));

        let (commands2, _inbox2) = mpsc::channel();
        let alive = Arc::new(AtomicBool::new(true));
        let mut power = Power {
            worker: Some(commands2),
            worker_alive: Some(alive),
            action_in_flight: true,
            ..Power::default()
        };
        POWER_REFRESH_PENDING.store(true, Ordering::Release);
        power.worker_ended();
        assert!(power.worker.is_none());
        assert!(power.worker_alive.is_none());
        assert!(!power.action_in_flight);
        assert!(!POWER_REFRESH_PENDING.load(Ordering::Acquire));
    }

    #[test]
    fn sleep_backoff_doubles_and_caps() {
        let d1 = next_backoff(SLEEP_BACKOFF_MIN);
        assert_eq!(d1, SLEEP_BACKOFF_MIN * 2);
        assert_eq!(next_backoff(SLEEP_BACKOFF_MAX), SLEEP_BACKOFF_MAX);
        assert_eq!(
            next_backoff(std::time::Duration::from_secs(20)),
            SLEEP_BACKOFF_MAX
        );
    }

    #[test]
    fn retry_inhibitor_succeeds_after_transient_failures_with_backoff() {
        let mut attempts = 0usize;
        let mut sleeps = Vec::new();
        let backoffs = [
            std::time::Duration::from_millis(10),
            std::time::Duration::from_millis(20),
            std::time::Duration::from_millis(40),
        ];
        let got = retry_inhibitor(
            &backoffs,
            || {
                attempts += 1;
                if attempts == 3 {
                    Some("fd")
                } else {
                    None
                }
            },
            |delay| sleeps.push(delay),
        );
        assert_eq!(got, Some("fd"));
        assert_eq!(attempts, 3);
        assert_eq!(sleeps, backoffs[..2]);

        let mut fail_sleeps = Vec::new();
        let missed: Option<&str> =
            retry_inhibitor(&backoffs, || None, |delay| fail_sleeps.push(delay));
        assert_eq!(missed, None);
        assert_eq!(fail_sleeps, backoffs);
    }
}
