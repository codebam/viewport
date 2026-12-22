use crate::dbus::sync::connection::BuildBlocking as _;
// SPDX-License-Identifier: GPL-3.0-or-later
//
// Notifications. Ports src/notification.c.
//
// Nothing on a Linux desktop sends a notification to the compositor. They go
// over D-Bus, to whichever program has claimed org.freedesktop.Notifications —
// usually mako or dunst, which then draw their own windows. That works, but it
// means notification styling is a second configuration language in a second
// program, and the notifications themselves are ordinary layer-shell surfaces
// the shell knows nothing about.
//
// Here the compositor claims the name itself and forwards each notification to
// the shell, which draws it as part of the desktop. The styling is the
// stylesheet already open in the editor, and a notification can sit inside the
// shell's own idea of the screen rather than floating over it as a separate
// client.
//
// The D-Bus interface is small but exacting: identifiers must be reusable so a
// program can replace its own previous notification rather than stacking
// duplicates, actions must be answered by name, and closing must say why.
//
// It runs on a thread of its own. zbus wants an async runtime and this
// compositor's loop is GLib with calloop nested inside it; rather than make
// those three agree, the service owns a thread and talks to the compositor
// through a channel, which is the only shared state.

use crate::dbus::sync::EmitSignalExt as _;
use crate::dbus::sync::NameRequestExt as _;
use crate::dbus_util::Deadline;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use viewport_ipc::event::{Notification, NotificationAction};

use crate::text::truncate;

/// What the D-Bus thread sends the compositor.
#[derive(Debug)]
pub enum Message {
    Add(Box<Notification>),
    /// Closed by the sender, rather than by the user.
    Close(u32),
}

/// Why a notification ended, as `NotificationClosed` reports it.
///
/// The numbers are the specification's and a client may act on them: an
/// application that sees `Dismissed` knows the user saw it, and one that sees
/// `Expired` does not.
#[derive(Debug, Clone, Copy)]
pub enum CloseReason {
    Expired = 1,
    Dismissed = 2,
    ByRequest = 3,
}

/// How many notification owners are remembered before the oldest are dropped.
///
/// A ceiling, not a working set: a session with this many live notifications
/// is one where an owner that falls back to broadcasting its close signal is
/// not the problem. See the insert in `notify` for why nothing else prunes it.
const MAX_OWNERS: usize = 4096;

// Byte and entry ceilings on what a D-Bus client can make the compositor hold
// and broadcast. A sender is any application on the session bus: its strings
// are untrusted input, and without these an application could hand over a
// notification whose app name, body or action list is as large as the bus lets
// it be — then have every one of them kept in the history and re-serialised to
// the shell on every notification.
//
// Truncation happens at ingestion, on UTF-8 character boundaries, so the
// compositor never stores the oversized form at all. A cap that cuts a
// multi-byte character is worse than the memory: the shell receives a string
// that cannot be parsed as text.

/// The most an `app_name` may contribute.
const MAX_APP_NAME: usize = 256;
/// The most a `summary` may contribute.
const MAX_SUMMARY: usize = 1024;
/// The most a `body` may contribute. Bodies are prose and get the most room.
const MAX_BODY: usize = 16 * 1024;
/// The most an action key may contribute.
const MAX_ACTION_KEY: usize = 256;
/// The most an action label may contribute.
const MAX_ACTION_LABEL: usize = 256;
/// The most actions that are kept. The flat D-Bus list has two strings each.
const MAX_ACTIONS: usize = 64;
/// The most an icon or art URL may contribute.
const MAX_ART_URL: usize = 2048;
/// How many notifications may be waiting for the compositor at once.
///
/// The D-Bus side runs on its own connection and answers `Notify` faster than
/// the desktop can draw popups, so the channel is the pressure valve between
/// them. It is the *senders* that are bounded here: past the cap a client is
/// told its notification was refused rather than allowed to fill the
/// compositor's heap with boxes it will not draw for minutes.
pub const MAX_PENDING_NOTIFICATIONS: usize = 256;

/// The most a `sound-file` hint may contribute: a path, not a payload.
const MAX_SOUND_FILE: usize = 4096;
/// The most a `sound-name` hint may contribute: a theme name.
const MAX_SOUND_NAME: usize = 256;

/// The half of the service the compositor keeps.
pub struct Notifications {
    /// Signals back to D-Bus: a notification the user acted on or dismissed.
    outbound: Option<crate::dbus::sync::Connection>,
    /// The last id handed out, shared with the D-Bus thread because both ends
    /// allocate them.
    next: Arc<AtomicU32>,
    /// Which connection owns which id, by the sender's unique bus name.
    ///
    /// An id is a handle: whoever holds one can replace the notification,
    /// close it, and is the one its `ActionInvoked` and `NotificationClosed`
    /// go to. Recorded here when an id is given out, so that a stranger's
    /// `replaces_id` can be refused and a signal can be addressed to its
    /// owner rather than shouted at the whole session. Shared with the D-Bus
    /// thread, which is the only one that learns a sender's name.
    owners: Arc<Mutex<HashMap<u32, String>>>,
    /// What a notification that names no sound of its own plays.
    ///
    /// Behind a lock and shared with the D-Bus thread because the
    /// configuration is reloadable: `apply_config` writes it here and the
    /// server thread reads it on the next notification, rather than the
    /// setting being fixed at the moment the bus name was claimed.
    default_sound: Arc<Mutex<Option<crate::sound::Sound>>>,
    /// Whether notifications are retained after the popup goes.
    ///
    /// The history limit is the authoritative switch: a limit of zero means
    /// nothing is kept, so claiming `persistence` then would promise a
    /// client the one thing this session turned off. Behind a lock and
    /// shared with the D-Bus thread, like `default_sound`, because the
    /// configuration is reloadable: `set_history_limit` writes it here and
    /// `GetCapabilities` reads it on the next call.
    retained: Arc<Mutex<bool>>,
}

impl Default for Notifications {
    fn default() -> Self {
        Self {
            outbound: None,
            // Zero means "allocate one" in the protocol, so ids start at one.
            next: Arc::new(AtomicU32::new(1)),
            owners: Arc::new(Mutex::new(HashMap::new())),
            default_sound: Arc::new(Mutex::new(None)),
            retained: Arc::new(Mutex::new(true)),
        }
    }
}

/// How long any single call on the notification connection may run.
///
/// zbus's default is no bound at all, so a bus daemon that stopped answering
/// left the calling thread waiting for an answer that never came. This is the
/// bound every other worker's connection sets (see `crate::dbus`), and it is
/// what eventually collects a thread [`SIGNAL_TIMEOUT`] walked away from.
const CALL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);

/// How long the event loop waits for the bus to take one signal.
///
/// A signal is written, not answered — an honest session bus takes it in
/// microseconds — so this only bounds how long a wedged one may hold the
/// compositor's own thread. Both signals go out from the event loop
/// (`ViewportState`'s request handling), where a stall is a dropped frame.
const SIGNAL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(1);

/// How long startup waits for the bus before giving up on notifications.
///
/// Connecting, serving the interface and claiming the name are round trips to
/// the daemon, and [`Notifications::start`] is called on the compositor's own
/// thread on its way into the event loop: a daemon that cannot answer in this
/// long costs the session its notifications, not its desktop.
const START_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

impl Notifications {
    /// Claim the bus name and start serving.
    ///
    /// A failure here is not fatal: a session with no D-Bus, or one where mako
    /// already holds the name, still has a working compositor — it just has no
    /// notifications, which is what it had a moment ago anyway.
    ///
    /// The work happens on a thread of its own and this waits for it with a
    /// stopwatch. Every step is a round trip to the bus daemon — connecting,
    /// serving the interface, claiming the name — and this is called on the
    /// compositor's own thread, on its way into the event loop: a daemon that
    /// stopped answering would have kept the desk black until it recovered.
    /// A run that loses the race gets no notifications; the thread it walked
    /// away from drops the connection when its closure ends, which gives the
    /// name back. See `crate::dbus_util::with_deadline`.
    pub fn start(
        &mut self,
        sender: smithay::reexports::calloop::channel::SyncSender<Message>,
        session_compositor: bool,
        headless: bool,
    ) -> anyhow::Result<()> {
        let next = self.next.clone();
        let owners = self.owners.clone();
        let default_sound = self.default_sound.clone();
        let retained = self.retained.clone();

        let built = crate::dbus_util::with_deadline(
            START_TIMEOUT,
            "notifications-bus",
            move || -> anyhow::Result<crate::dbus::sync::Connection> {
                let server = Server {
                    sender,
                    next,
                    owners,
                    default_sound,
                    retained,
                    // A headless run, or one with no sound server, gets no
                    // sounds and every other part of a notification unchanged;
                    // see `sound::Player::for_run`.
                    player: crate::sound::Player::for_run(headless),
                };

                let connection = crate::dbus::sync::connection::Builder::session()
                    .method_timeout(CALL_TIMEOUT)
                    .serve_at("/org/freedesktop/Notifications", server)
                    .build_blocking()?;

                // The name, asked for with flags of our own rather than the
                // builder's `.name()`, which uses zbus's defaults. See
                // `crate::dbus::name_flags`: the compositor queues for this
                // name and never takes it, so a notification daemon somebody
                // starts wins and the compositor gets it back when that daemon
                // exits.
                // Asked for at all only by the session's own compositor — see
                // `crate::dbus::may_claim`, the rule this obeys like every
                // other name.
                if crate::dbus::may_claim(session_compositor) {
                    let reply = connection
                        .take_name("org.freedesktop.Notifications", crate::dbus::name_flags());
                    crate::dbus::log_name_reply("org.freedesktop.Notifications", reply);
                } else {
                    crate::dbus::log_name_skipped("org.freedesktop.Notifications");
                }

                Ok(connection)
            },
        );

        match built {
            Deadline::Answered(Ok(connection)) => {
                self.outbound = Some(connection);
                Ok(())
            }
            Deadline::Answered(Err(e)) => Err(e),
            // The stopwatch expired. The session gets on without
            // notifications rather than waiting for a bus that is not
            // answering.
            Deadline::Expired => Err(anyhow::anyhow!(
                "the session bus did not answer within {START_TIMEOUT:?}"
            )),
            // Not the bus failing to answer: no thread could be made to ask.
            Deadline::Unspawned(error) => Err(anyhow::anyhow!(
                "the session bus could not be asked: no deadline thread: {error}"
            )),
        }
    }

    /// The owner map, for the history to prune evictions from.
    pub fn owners(&self) -> Arc<Mutex<HashMap<u32, String>>> {
        self.owners.clone()
    }

    /// What to play for a notification that names no sound of its own.
    ///
    /// Called on every configuration load, including reloads, so this is also
    /// how a sound is taken away again — `None` silences the default without
    /// touching what a sender asks for explicitly.
    pub fn set_default_sound(&self, sound: Option<crate::sound::Sound>) {
        if let Ok(mut default) = self.default_sound.lock() {
            *default = sound;
        }
    }

    /// Whether notifications are retained after the popup goes.
    ///
    /// Applied on every configuration load, alongside the history limit
    /// itself: a limit of zero drops the claim with it, so a reload that
    /// turned the centre off stops promising `persistence` on the next
    /// `GetCapabilities` rather than at the next restart.
    pub fn set_history_limit(&self, limit: usize) {
        if let Ok(mut retained) = self.retained.lock() {
            *retained = limit > 0;
        }
    }

    /// Tell the sender its notification was acted on.
    ///
    /// To the sender, and to it alone: an action is a private answer between
    /// the desktop and the application that offered the button, and a signal
    /// broadcast to every connection would let any program on the bus learn
    /// which buttons somebody presses.
    pub fn invoke_action(&self, id: u32, action: &str) {
        self.emit_to_owner(id, "ActionInvoked", (id, action.to_owned()));
    }

    /// Tell the sender its notification is gone, and why.
    ///
    /// The owner row is deliberately *not* dropped here. This is the popup
    /// half of the lifecycle — an expiry, a dismissal, an action taken — and
    /// every one of those leaves the notification in the centre, which is what
    /// the centre is for. Dropping the owner turned an id whose record was
    /// still live into an unowned one: any process on the bus could then close
    /// it, its `ActionInvoked` fell back to broadcasting to every connection
    /// (the invariant `invoke_action`'s own comment states), and the owner's
    /// `replaces_id` stopped resolving and stacked duplicates.
    ///
    /// The rows leave when the id is finished everywhere: with the record, in
    /// `History::forget`, `clear` and the eviction in `trim` — for ids whose
    /// popup is already gone — and with the popup, in `History::popup_ended`,
    /// for ids the centre no longer holds. For a shell that never draws what
    /// it is sent, the safety net in `notify` catches the row.
    pub fn closed(&self, id: u32, reason: CloseReason) {
        self.emit_to_owner(id, "NotificationClosed", (id, reason as u32));
    }

    /// Emit one of the interface's signals, addressed to the notification's
    /// owner when this compositor knows who that is.
    ///
    /// An owner this process does not know — one from before a restart, say,
    /// or one the safety net evicted while the history entry lived — gets
    /// nothing rather than every connection on the bus getting it: an action
    /// is a private answer (see `invoke_action`), and broadcasting it to
    /// learn which buttons somebody presses is exactly what that invariant
    /// forbids. Dropping is the fail-closed answer; the owner is the only
    /// connection that could have acted on it anyway.
    fn emit_to_owner<T: serde::Serialize + zbus::DynamicType + Send + 'static>(
        &self,
        id: u32,
        signal: &str,
        body: T,
    ) {
        let destination = crate::dbus_util::lock_unpoisoned(&self.owners)
            .get(&id)
            .cloned();
        let Some(destination) = destination else {
            tracing::debug!("dropping {signal} for notification {id}: its owner is unknown");
            return;
        };
        self.emit(Some(destination), signal, body);
    }

    fn emit<T: serde::Serialize + zbus::DynamicType + Send + 'static>(
        &self,
        destination: Option<String>,
        signal: &str,
        body: T,
    ) {
        let Some(connection) = self.outbound.as_ref() else {
            return;
        };
        // Handed to a thread with a stopwatch rather than emitted here. Both
        // callers run on the compositor's own event loop, and a bus daemon
        // that has stopped reading its socket would hold the frame until it
        // started again. A signal is written rather than answered, so an
        // honest bus never gets near the deadline; see
        // `crate::dbus_util::with_deadline` for the thread's fate when a
        // wedged one does.
        let connection = connection.clone();
        let signal_name = signal.to_owned();
        let emitted =
            crate::dbus_util::with_deadline(SIGNAL_TIMEOUT, "notification-signal", move || {
                connection.emit_blocking(
                    destination.as_deref(),
                    "/org/freedesktop/Notifications",
                    "org.freedesktop.Notifications",
                    signal_name.as_str(),
                    &body,
                )
            });
        match emitted {
            Deadline::Answered(Ok(())) => {}
            Deadline::Answered(Err(e)) => tracing::warn!("could not emit {signal}: {e}"),
            Deadline::Expired => tracing::warn!(
                "could not emit {signal}: the bus did not take it within {SIGNAL_TIMEOUT:?}"
            ),
            Deadline::Unspawned(error) => tracing::warn!(
                "could not emit {signal}: could not be asked: no deadline thread: {error}"
            ),
        }
    }
}

/// The object on the bus.
struct Server {
    sender: smithay::reexports::calloop::channel::SyncSender<Message>,
    next: Arc<AtomicU32>,
    /// Which connection owns which id; see `Notifications::owners`.
    owners: Arc<Mutex<HashMap<u32, String>>>,
    default_sound: Arc<Mutex<Option<crate::sound::Sound>>>,
    /// Whether notifications are retained; see `Notifications::set_history_limit`.
    retained: Arc<Mutex<bool>>,
    /// Absent when there is no sound server to play through.
    player: Option<crate::sound::Player>,
}

/// The id a notification gets, given what the sender asked to replace.
///
/// `replaces_id` is honoured only when the sender asking is the one the id
/// was given to. The specification scopes replacement to the sender, and for
/// good reason: an id is a handle, so honouring a stranger's guess would let
/// one application overwrite another's notification on screen, close it, and
/// receive the actions meant for it. mako tracks the same pair. Anything
/// else — a zero, an id nobody holds, somebody else's — is a fresh
/// allocation, which is the forgiving answer: the sender's notification
/// appears either way, and the owner of the named id keeps theirs.
///
/// `sender` absent means there is nobody to check against — the bus did not
/// say, which does not happen for a real call — and the id is then taken at
/// its word, as every version of this did before there was an owner to check.
fn resolve_id(
    next: &AtomicU32,
    owners: &HashMap<u32, String>,
    replaces_id: u32,
    sender: Option<&str>,
) -> u32 {
    let owned = match sender {
        Some(sender) => owners
            .get(&replaces_id)
            .is_some_and(|owner| owner == sender),
        None => replaces_id != 0,
    };
    if replaces_id != 0 && owned {
        // And the counter is moved past it. Both ends allocate ids, and a
        // replacement id honoured but not accounted for was handed out
        // again later as if it were fresh: two live notifications with one
        // id, and dismissing either closed the other.
        next.fetch_max(replaces_id.saturating_add(1), Ordering::Relaxed);
        return replaces_id;
    }
    if replaces_id != 0 {
        tracing::debug!(
            "notification replaces_id {replaces_id} is not this sender's; allocating fresh"
        );
    }
    // Zero is the protocol's "allocate me one", never an id of its own: a
    // sender handed it back would be holding a handle that means "give me a
    // fresh one". Nor is an id anybody still holds fresh. The counter is a
    // `u32` and wraps past `u32::MAX`, and a fresh id that landed back on a
    // live one would be two notifications under one handle — dismissing
    // either closes the other, which is the failure the accounting above
    // exists to prevent. The wrap skips both.
    loop {
        let id = next.fetch_add(1, Ordering::Relaxed);
        if id != 0 && !owners.contains_key(&id) {
            return id;
        }
    }
}

/// Put an id's owner row back the way it was before a refused delivery.
///
/// `recorded` is what [`Server::notify`] wrote into the map: `None` when the
/// sender had no unique name to record, `Some(previous)` when it wrote a row —
/// where `previous` is what was there before, which for a replacement is the
/// same owner's earlier row and for a fresh id is nothing at all.
fn restore_owner(owners: &Mutex<HashMap<u32, String>>, id: u32, recorded: Option<Option<String>>) {
    let Some(previous) = recorded else {
        return;
    };
    let mut owners = crate::dbus_util::lock_unpoisoned(owners);
    match previous {
        Some(previous) => {
            owners.insert(id, previous);
        }
        None => {
            owners.remove(&id);
        }
    }
}

/// Whether this caller may close this id.
///
/// An id whose owner is known is closed only by its owner — closing is the
/// other half of the handle `replaces_id` is, and a program that could close
/// anything could take every notification on the desktop down. An id nobody
/// claims stays closable by anyone, which is what it always was: refusing on
/// a guess is how a legitimate close stops working.
fn may_close(owners: &HashMap<u32, String>, id: u32, sender: Option<&str>) -> bool {
    match (owners.get(&id), sender) {
        (Some(owner), Some(sender)) => owner == sender,
        _ => true,
    }
}

#[zbus::interface(name = "org.freedesktop.Notifications")]
impl Server {
    /// The one method that matters. Returns the id the sender should use to
    /// replace or close this notification later.
    ///
    /// The id is only returned for a notification that was actually handed
    /// over. A sender told `Ok` when the compositor side had gone would spend
    /// the rest of its life waiting for an action or a close that can never
    /// come; an error reply is how it learns to try again or give up.
    #[allow(clippy::too_many_arguments)]
    fn notify(
        &self,
        app_name: String,
        replaces_id: u32,
        app_icon: String,
        summary: String,
        body: String,
        actions: Vec<String>,
        hints: HashMap<String, zbus::OwnedVariant>,
        expire_timeout: i32,
        #[zbus(header)] header: zbus::message::Header<'_>,
    ) -> Result<u32, zbus::fdo::Error> {
        // The unique name of whoever is asking, which is what replacement and
        // closing are checked against. Well-known names would be spoofable —
        // a program could ask for another's name and inherit its
        // notifications — but a unique name is handed out by the bus itself.
        let sender = header.sender().map(|name| name.to_string());

        // Caps before anything stores or forwards these. The D-Bus thread is
        // handling a message from any application on the session bus, and this
        // is the last place where the unbounded form is still ours to drop.
        let app_name = truncate(&app_name, MAX_APP_NAME, "notification app name");
        let icon = truncate(&app_icon, MAX_ART_URL, "notification icon");
        let summary = truncate(&summary, MAX_SUMMARY, "notification summary");
        let body = truncate(&body, MAX_BODY, "notification body");
        let mut actions = actions;
        if actions.len() > MAX_ACTIONS * 2 {
            tracing::debug!(
                "notification actions truncated from {} to {} strings \
                 ({MAX_ACTIONS} actions)",
                actions.len(),
                MAX_ACTIONS * 2
            );
            actions.truncate(MAX_ACTIONS * 2);
        }

        // The id is resolved against the owner map as it is, and the owner row
        // recorded in the same critical section: a row written after this
        // resolution could not be the row the resolution saw, and a row
        // written after the delivery below would be one the compositor was
        // already free to use the id without — see `notify`'s delivery
        // comment.
        //
        // The lock is recovered when poisoned (`lock_unpoisoned`) rather than
        // trusting a `replaces_id` the map never vouched for: a poisoned mutex
        // is a panic elsewhere, not a reason to hand the handle to a stranger.
        let (id, recorded) = {
            let mut owners = crate::dbus_util::lock_unpoisoned(&self.owners);
            let id = resolve_id(&self.next, &owners, replaces_id, sender.as_deref());
            // An id with no known owner stays unowned rather than owned by an
            // empty string: an unknown owner is one anybody may close, and
            // that is what it always was. `recorded` is what this id's row was
            // before — `None` for a fresh id — so a refused delivery can put
            // the map back exactly as it found it.
            let recorded = sender
                .as_ref()
                .map(|sender| owners.insert(id, sender.clone()));
            // A safety net, not the working rule. The history drops an
            // evicted entry's owner row (`History::trim`), every close path
            // drops its own, and a popup that outlives its entry drops its row
            // when it ends (`History::popup_ended`); this only catches rows
            // whose id left the centre while its popup never reported an end —
            // a shell that drew nothing, a zero-limit history, no owner map
            // wired at all. Ids are monotonic, so the smallest are the oldest.
            if owners.len() > MAX_OWNERS * 2 {
                let mut ids: Vec<u32> = owners.keys().copied().collect();
                ids.sort_unstable();
                for old in ids.into_iter().take(owners.len() - MAX_OWNERS) {
                    owners.remove(&old);
                }
            }
            (id, recorded)
        };

        let notification = Notification {
            id,
            app_name,
            icon,
            summary,
            body,
            urgency: urgency(&hints),
            timeout: expire_timeout,
            actions: parse_actions(&actions),
            at: now(),
        };

        // Delivered with the owner row already in place, and the row put back
        // if the handoff is refused. The compositor is another thread: the
        // moment `try_send` wakes it, it may draw the popup, have the user act
        // on it, and emit `ActionInvoked`/`NotificationClosed` or drop the
        // entry — every one of those consults this map. Recording the owner
        // after the send left a window in which each of them saw the id
        // unowned: the signals were dropped, and a `forget` that ran before
        // the insert left a row behind for a record that no longer existed.
        //
        // A refused notification leaves nothing recorded: the history never
        // records a refused entry, so a row taken here would leak until the
        // `MAX_OWNERS` safety net reaped it.
        match self.sender.try_send(Message::Add(Box::new(notification))) {
            Ok(()) => {
                // Before the notification goes to the shell, not after: the
                // shell is a web page being drawn and this is a queueing call
                // that does not wait for playback, so putting it first is the
                // sound and the window arriving together rather than the sound
                // trailing the paint.
                //
                // A replacement sounds too, as it does in mako and dunst. The
                // hint for a sender that does not want that is `suppress-sound`,
                // which is the one it already has to set for its own progress
                // bar not to be a hundred beeps in every other notification
                // daemon. It plays only now, on delivery, so a refused
                // notification is silent.
                if let Some(player) = self.player.as_ref() {
                    let default = self.default_sound.lock().ok().and_then(|d| d.clone());
                    if let Some(sound) = sound(&hints, default) {
                        player.play(&sound);
                    }
                }

                Ok(id)
            }
            Err(error) => {
                restore_owner(&self.owners, id, recorded);
                match error {
                    // The desktop is behind. Telling the sender is the
                    // specification's own answer for a notification that was
                    // not taken, and it is the only one that does not grow
                    // this process on a client's request.
                    std::sync::mpsc::TrySendError::Full(_) => {
                        tracing::warn!(
                            "notification {id} refused: {MAX_PENDING_NOTIFICATIONS} are already \
                             waiting for the desktop"
                        );
                        Err(zbus::fdo::Error::Failed(
                            "too many notifications are waiting for the desktop".to_owned(),
                        ))
                    }
                    // The compositor side dropped the channel: the shell is
                    // gone or going. The sender is told, and the log says why
                    // a notification that was accepted never appeared.
                    std::sync::mpsc::TrySendError::Disconnected(_) => {
                        tracing::error!(
                            "notification {id} could not be delivered: the compositor side is gone"
                        );
                        Err(zbus::fdo::Error::Failed(
                            "the notification could not be delivered to the compositor".to_owned(),
                        ))
                    }
                }
            }
        }
    }

    fn close_notification(
        &self,
        id: u32,
        #[zbus(header)] header: zbus::message::Header<'_>,
    ) -> Result<(), zbus::fdo::Error> {
        // A close of somebody else's notification is refused silently, in the
        // shape the specification gives a close of one that is not there: the
        // sender has no way to act on the difference, and an error reply
        // would only tell an attacker their guess was right.
        let sender = header.sender().map(|name| name.to_string());
        // Recovering a poisoned lock rather than failing open: a panic
        // elsewhere must not turn every close into an allowed one.
        let owned = may_close(
            &crate::dbus_util::lock_unpoisoned(&self.owners),
            id,
            sender.as_deref(),
        );
        if !owned {
            tracing::debug!("close of notification {id} refused: the caller is not its owner");
            return Ok(());
        }

        // Same story as `notify`: a close request that vanishes into a dead
        // channel leaves the sender believing its notification is gone when
        // it is still on screen, and blocking `send` would stall zbus dispatch
        // when the queue is full.
        match self.sender.try_send(Message::Close(id)) {
            Ok(()) => Ok(()),
            Err(std::sync::mpsc::TrySendError::Full(_)) => {
                tracing::warn!(
                    "close of notification {id} refused: {MAX_PENDING_NOTIFICATIONS} messages \
                     are already waiting for the desktop"
                );
                Err(zbus::fdo::Error::Failed(
                    "too many notifications are waiting for the desktop".to_owned(),
                ))
            }
            Err(std::sync::mpsc::TrySendError::Disconnected(_)) => {
                tracing::error!(
                    "close of notification {id} could not be delivered: the compositor side is gone"
                );
                Err(zbus::fdo::Error::Failed(
                    "the close request could not be delivered to the compositor".to_owned(),
                ))
            }
        }
    }

    /// What this implementation supports. A sender checks these before using
    /// them, so claiming something absent is worse than claiming nothing.
    ///
    /// The two conditional claims mirror the two switches that turn the
    /// behaviour off: `sound` needs a player to play through, and
    /// `persistence` needs a history that keeps anything. Each is dropped
    /// the moment its switch goes off, so the answer tracks the session
    /// rather than the binary.
    fn get_capabilities(&self) -> Vec<String> {
        let mut capabilities = vec![
            "actions".to_owned(),
            "body".to_owned(),
            // No "body-markup": the shell draws the body with `textContent`
            // (see `showNotification` in `data/shell/notifications.js`), so
            // promising markup would show tags as text rather than render
            // them. The `body` above is plain text, which is what the shell
            // does render.
        ];
        // Retained only when the history keeps anything. A client that
        // trusts `persistence` drops its own reminding function; with
        // `notifications.history: 0` this session keeps no record at all,
        // so the claim would be the one the note above warns against.
        if *crate::dbus_util::lock_unpoisoned(&self.retained) {
            capabilities.push("persistence".to_owned());
        }
        // Only when there is something to play through. A session with no
        // sound server claiming "sound" is exactly the absent capability the
        // note above warns about: a sender that sets `suppress-sound` and
        // plays its own would go silent on the strength of the claim.
        if self.player.is_some() {
            capabilities.push("sound".to_owned());
        }
        capabilities
    }

    fn get_server_information(&self) -> (String, String, String, String) {
        (
            "viewport".to_owned(),
            "viewport".to_owned(),
            env!("CARGO_PKG_VERSION").to_owned(),
            // The specification version implemented, not this program's.
            "1.2".to_owned(),
        )
    }
}

/// Actions arrive as a flat list of alternating key and label.
///
/// A trailing key with no label is dropped rather than shown with an empty
/// one: a button with no text is a button nobody can use.
/// Seconds since the epoch, or zero if the clock is before it.
///
/// Zero is also what a notification built without a stamp carries, and the
/// shell draws both the same way — as no time rather than as 1970.
fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|since| since.as_secs())
        .unwrap_or(0)
}

/// How many notifications are kept unless the configuration says otherwise.
///
/// A centre is read by scrolling, and the entries below the first screenful
/// are ones somebody is looking for rather than at. Fifty is a working day of
/// an ordinary desk and a few hundred kilobytes at the outside.
pub const DEFAULT_HISTORY: usize = 50;

/// The largest history limit the configuration may ask for.
///
/// The socket refuses anything above this; the file path and the settings
/// overlay reach `History::set_limit` without that check, so the ceiling is
/// applied here too — like `Clipboard::set_limit`'s — and `limit()` reports
/// the value actually in force rather than the one written down.
pub(crate) const MAX_HISTORY_LIMIT: usize = 10_000;

/// The most entries the centre keeps even if the configuration asks for more.
///
/// `history_limit` is a preference, not a promise: a value with a malformed or
/// hostile spelling used to put an unbounded `Vec` here, and every change
/// cloned and re-serialised the whole thing. The byte ceiling below is the
/// real bound; this one keeps the entry count sane for a list of tiny
/// notifications.
const MAX_HISTORY_ENTRIES: usize = 4096;

/// The most notification payload bytes one history republish may carry.
///
/// The fields are each capped at ingestion, so this is a second ceiling for
/// the sum of up to `MAX_HISTORY_ENTRIES` of them. Two megabytes is far more
/// than a centre a person can scroll to, and it bounds both the clone
/// [`viewport_ipc::Event::NotificationHistory`] needs and its serialisation.
const MAX_HISTORY_BYTES: usize = 2 * 1024 * 1024;

/// What one entry costs the history and a republish, close enough to bound it.
///
/// A fixed overhead stands in for the id and timestamps; the variable part is
/// every byte of text the shell will be sent.
fn notification_bytes(notification: &Notification) -> usize {
    let actions: usize = notification
        .actions
        .iter()
        .map(|action| action.key.len() + action.label.len())
        .sum();
    64 + notification.app_name.len()
        + notification.icon.len()
        + notification.summary.len()
        + notification.body.len()
        + actions
}

/// What was notified, kept after the popup has gone.
///
/// A notification is a popup and then it is nothing: one that arrived over a
/// fullscreen game, or while the screens were blanked, was never seen and
/// cannot be gone back to. That is what every desktop's notification centre
/// is for — and what a second daemon is usually installed to keep, while the
/// only copy that ever existed was in this process, on its way to the shell.
///
/// So it is kept here rather than in the shell. The shell is a web page that
/// is restarted when it crashes and reloaded when its stylesheet changes, and
/// a history that lived there would be lost by both. This survives either,
/// because the page asks for it again on load — see `notification.list`.
///
/// Newest first, which is the order a centre shows them in.
pub struct History {
    entries: Vec<Notification>,
    limit: usize,
    /// The service's owner map, once the event loop has wired it.
    ///
    /// An id leaves the centre when it is evicted, not only when the user
    /// forgets it — a shell that never draws, a persistent notification, a
    /// flood that pushes an old id out. The owner has no other signal for that
    /// case, so eviction is where the row goes with the entry; without it a
    /// sender that only ever sends grows the map for the session.
    ///
    /// But only once the popup is gone too. A flood can evict the record of a
    /// notification that is still on screen — a critical one never expires,
    /// and the shell draws it until the user dismisses it — and an id whose
    /// popup is still up is still the sender's: its `ActionInvoked` and
    /// `NotificationClosed` are addressed through this row, and a stranger's
    /// `CloseNotification` is refused because of it. See [`Self::ended`].
    owners: Option<Arc<Mutex<HashMap<u32, String>>>>,
    /// Ids whose popup is gone while the centre still holds their record.
    ///
    /// Exactly the ids in `entries` whose `notification.dismiss`/`expire`
    /// (or an action, which finishes a notification outright) has been seen.
    /// Their owner row has nothing left to serve but the centre record, so it
    /// leaves with it. Every other id is either still on screen — the row
    /// must survive eviction, see [`Self::owners`] — or gone from both, which
    /// [`Self::popup_ended`] settles on the spot. Membership is kept a subset
    /// of `entries`, so this is bounded by the history limit.
    ended: std::collections::HashSet<u32>,
}

impl Default for History {
    fn default() -> Self {
        Self {
            entries: Vec::new(),
            limit: DEFAULT_HISTORY,
            owners: None,
            ended: std::collections::HashSet::new(),
        }
    }
}

impl History {
    /// How many to keep. Zero turns the centre off and empties it, which is
    /// what a session that would rather keep no record asks for.
    ///
    /// Applied on reload as well as at startup, so lowering it takes the
    /// oldest entries away rather than waiting for them to age out.
    ///
    /// `retained` is the same fact from the bus side: a history that keeps
    /// nothing must not claim `persistence`.
    pub fn set_limit(&mut self, limit: usize) {
        // The config file and the `settings.json` overlay reach this without
        // the control socket's ceiling, so it is applied here as well: a file
        // saying `usize::MAX` used to advertise (and save) a limit the socket
        // refused. Mirrors `Clipboard::set_limit`.
        self.limit = limit.min(MAX_HISTORY_LIMIT);
        self.trim();
    }

    /// The limit actually in force, clamps included.
    ///
    /// What the `config` event carries for `notifications.history` has to be
    /// this rather than what the file asked for, or the panel and `config.save`
    /// would show and write a value the runtime does not hold.
    pub fn limit(&self) -> usize {
        self.limit
    }

    pub fn entries(&self) -> &[Notification] {
        &self.entries
    }

    /// Give the history the owner map it prunes from on eviction.
    ///
    /// Called once by the event loop that owns both halves. Until it is set,
    /// eviction drops entries only; the count safety in `Server::notify` still
    /// bounds the map.
    pub fn share_owners(&mut self, owners: Arc<Mutex<HashMap<u32, String>>>) {
        self.owners = Some(owners);
    }

    /// Drop the owners of ids that are finished.
    ///
    /// The map comes from the event loop that owns both halves; until it is
    /// wired, nothing is dropped here and the count safety in `Server::notify`
    /// bounds it instead.
    fn forget_owners(&self, ids: &[u32]) {
        let Some(owners) = self.owners.as_ref() else {
            return;
        };
        // Recover a poisoned lock (`lock_unpoisoned`), like every other site
        // that touches this map: a panic elsewhere must not silently turn
        // pruning off for the rest of the session.
        let mut owners = crate::dbus_util::lock_unpoisoned(owners);
        for id in ids {
            owners.remove(id);
        }
    }

    /// Let go of ids that have just left the centre.
    ///
    /// An id whose popup has already gone is finished — neither the centre nor
    /// the screen has anything left to route — so its owner row leaves with
    /// it. An id whose popup is still up does not: the popup is the sender's
    /// until it ends, and [`Self::popup_ended`] drops the row then. That is
    /// the whole reason ownership is tracked separately from the entry, and
    /// what a flood of notifications used to get wrong.
    fn release(&mut self, ids: &[u32]) {
        let mut finished: Vec<u32> = Vec::new();
        for id in ids {
            // `ended` holds only ids in `entries` (see the field), so an id
            // that is not in it here is one whose popup is still live.
            if self.ended.remove(id) {
                finished.push(*id);
            }
        }
        self.forget_owners(&finished);
    }

    /// Record one, and say whether anything changed.
    ///
    /// A replacement — a sender reusing its own id for a progress bar, a chat
    /// window counting up — replaces the entry it names rather than stacking
    /// beside it, and moves to the top: it is news again. Without that a file
    /// copy would fill the centre by itself.
    pub fn record(&mut self, notification: &Notification) -> bool {
        if self.limit == 0 {
            return false;
        }
        self.entries.retain(|kept| kept.id != notification.id);
        // A popup that comes back — a replacement of an id that had already
        // gone — is live again, so the row must not be released with the
        // entry it replaces.
        self.ended.remove(&notification.id);
        self.entries.insert(0, notification.clone());
        self.trim();
        true
    }

    /// Drop one, and say whether it was there.
    ///
    /// The owner row goes with the entry, the way an eviction's does in
    /// `trim`, once the popup is gone — the same rule, for the same reason:
    /// the centre no longer holds the id, so the only thing that could still
    /// need the row is a popup still on screen, and there are none of those
    /// once `popup_ended` has been seen. Leaving the row made a notification
    /// the centre no longer holds keep an owner the next `Notify` from the
    /// same sender would replace into a live slot — and an owner of nothing is
    /// a row that only the safety net in `notify` would ever have reaped.
    pub fn forget(&mut self, id: u32) -> bool {
        let before = self.entries.len();
        self.entries.retain(|kept| kept.id != id);
        let gone = self.entries.len() != before;
        if gone {
            self.release(&[id]);
        } else {
            // No entry to have held the id's owner row: `forget` is also how a
            // finished id's row is reaped when no entry ever reached the
            // history behind it — a zero limit, or one already evicted.
            // Leaving the row is how the map grows for the session, which is
            // why the already-forgotten `forget` in the centre reaps
            // unconditionally rather than only when an entry existed (see
            // `forgetting_twice...` test).
            self.forget_owners(&[id]);
            self.ended.remove(&id);
        }
        gone
    }

    /// Drop all of them, and say whether there were any.
    pub fn clear(&mut self) -> bool {
        let had = !self.entries.is_empty();
        if had {
            let ids: Vec<u32> = self.entries.iter().map(|kept| kept.id).collect();
            self.entries.clear();
            self.release(&ids);
        }
        had
    }

    /// Note that an id's popup is gone — dismissed, expired, or acted on.
    ///
    /// Called once per popup, after the sender has been told (`closed`), and
    /// it is the other half of eviction's rule: an id whose record is still in
    /// the centre keeps its owner row (the centre is the record of it, and
    /// that is what `replaces_id` and the close refusal serve), and one that
    /// is not finished anywhere — the flood that pushed it out of the centre
    /// was the last place it lived — loses the row here, where it used to leak
    /// until the `MAX_OWNERS` net. An id whose entry is still in the centre is
    /// remembered as ended, so that `forget`, `clear` or a later eviction can
    /// release its row at last.
    pub fn popup_ended(&mut self, id: u32) {
        if self.entries.iter().any(|kept| kept.id == id) {
            self.ended.insert(id);
            return;
        }
        // Nothing left anywhere: no popup and no record.
        self.forget_owners(&[id]);
    }

    fn trim(&mut self) {
        let mut evicted: Vec<u32> = Vec::new();
        // Newest first, so truncating the end drops the oldest.
        let limit = self.limit.min(MAX_HISTORY_ENTRIES);
        if self.entries.len() > limit {
            evicted.extend(self.entries[limit..].iter().map(|kept| kept.id));
            self.entries.truncate(limit);
        }
        let mut bytes: usize = self.entries.iter().map(notification_bytes).sum();
        while bytes > MAX_HISTORY_BYTES {
            let Some(oldest) = self.entries.pop() else {
                break;
            };
            bytes -= notification_bytes(&oldest);
            evicted.push(oldest.id);
        }
        self.release(&evicted);
    }
}

impl crate::state::ViewportState {
    /// Tell a notification's sender its popup is gone, and why.
    ///
    /// The one call every popup end goes through, because the order of its two
    /// halves is the point: `closed` addresses its signal *through* the owner
    /// row, so the row must still be there when it runs, and the history may
    /// only let go of it afterwards — see `History::popup_ended`, which keeps
    /// the row while the centre holds the record and drops it once nothing
    /// does.
    pub fn notification_ended(&mut self, id: u32, reason: CloseReason) {
        self.notifications.closed(id, reason);
        self.notification_history.popup_ended(id);
    }

    /// Send the centre what it is drawing.
    ///
    /// Pushed on every change rather than polled, which is what
    /// `clipboard.history` does and for the same reason: the shell draws it
    /// only while the centre is open, and a message on a notification is not
    /// a message on a timer.
    pub fn publish_notification_history(&mut self) {
        let event = self.notification_history_event();
        self.notify(&event);
    }

    /// Answer one `notification.list` asker with the history, on its own
    /// connection instead of broadcasting it to the shell and every
    /// subscriber.
    pub fn answer_notification_history(&mut self, client: u64) {
        let event = self.notification_history_event();
        self.answer(client, &event);
    }

    fn notification_history_event(&self) -> viewport_ipc::Event {
        viewport_ipc::Event::NotificationHistory {
            entries: self.notification_history.entries().to_vec(),
        }
    }
}

fn parse_actions(flat: &[String]) -> Vec<NotificationAction> {
    flat.as_chunks::<2>()
        .0
        .iter()
        .map(|pair| NotificationAction {
            key: truncate(&pair[0], MAX_ACTION_KEY, "notification action key"),
            label: truncate(&pair[1], MAX_ACTION_LABEL, "notification action label"),
        })
        .collect()
}

/// Urgency, defaulting to normal and clamped to critical.
///
/// The hint is a byte in the specification, but senders have been seen using
/// other integer types, so anything that converts is accepted. Values above
/// critical mean nothing the shell can style — urgency-3 and up have no CSS
/// rule — and the shell treats anything at or above critical as one that
/// never expires, so an unclamped 255 was a permanent, unstyled popup.
fn urgency(hints: &HashMap<String, zbus::OwnedVariant>) -> u8 {
    hints
        .get("urgency")
        .and_then(|value| {
            u8::try_from(value)
                .ok()
                .or_else(|| u32::try_from(value).ok().and_then(|v| u8::try_from(v).ok()))
        })
        .unwrap_or(1)
        .min(2)
}

/// What this notification should sound like, if anything.
///
/// Three hints, in the order the specification does *not* give — it lists
/// `sound-file`, `sound-name` and `suppress-sound` without saying how they
/// interact, so this picks:
///
/// * `suppress-sound` silences everything, including the configured default.
///   The hint means "I am playing my own", and a server that plays anyway is
///   two sounds for one event.
/// * `sound-file` before `sound-name`, matching what GNOME Shell does. A path
///   is unambiguous; a name resolves against the installed theme and may
///   resolve to nothing, so preferring the name would turn a sender that
///   helpfully sent both into silence on a machine with a thin theme.
/// * the configured default when a sender names neither, which is the case for
///   almost every notification on a desktop.
fn sound(
    hints: &HashMap<String, zbus::OwnedVariant>,
    default: Option<crate::sound::Sound>,
) -> Option<crate::sound::Sound> {
    if suppress_sound(hints) {
        return None;
    }
    // The sound hints are capped like every other string a sender chose: an
    // uncapped `sound-file` was cloned into `Sound`, queued (up to sixteen
    // clones in the bounded player queue), and decoded downstream, so a
    // multi-megabyte hint cost that on the D-Bus thread per notification.
    let file = hint_str(hints, "sound-file")
        .map(|value| truncate(value, MAX_SOUND_FILE, "notification sound-file hint"));
    let name = hint_str(hints, "sound-name")
        .map(|value| truncate(value, MAX_SOUND_NAME, "notification sound-name hint"));
    crate::sound::Sound::from_config(file.as_deref(), name.as_deref()).or(default)
}

/// A string hint, or nothing if it is absent or of another type.
fn hint_str<'a>(hints: &'a HashMap<String, zbus::OwnedVariant>, key: &str) -> Option<&'a str> {
    hints
        .get(key)
        .and_then(|value| <&str>::try_from(value).ok())
}

/// Whether the sender is playing its own sound and wants none from here.
///
/// A boolean in the specification, and read leniently for the same reason
/// [`urgency`] is: senders do send the other spellings, and the cost of
/// refusing them is a sender that asked for silence getting two sounds.
fn suppress_sound(hints: &HashMap<String, zbus::OwnedVariant>) -> bool {
    hints
        .get("suppress-sound")
        .and_then(|value| {
            bool::try_from(value).ok().or_else(|| {
                u32::try_from(value)
                    .ok()
                    .or_else(|| u8::try_from(value).ok().map(u32::from))
                    .map(|number| number != 0)
            })
        })
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One notification, with only the fields the history cares about set.
    fn kept(id: u32, summary: &str) -> Notification {
        Notification {
            id,
            app_name: "test".to_owned(),
            icon: String::new(),
            summary: summary.to_owned(),
            body: String::new(),
            urgency: 1,
            timeout: -1,
            actions: Vec::new(),
            at: 1_700_000_000,
        }
    }

    #[test]
    fn the_history_is_newest_first() {
        let mut history = History::default();
        history.record(&kept(1, "first"));
        history.record(&kept(2, "second"));
        let ids: Vec<u32> = history.entries().iter().map(|n| n.id).collect();
        assert_eq!(ids, vec![2, 1]);
    }

    #[test]
    fn a_replacement_takes_the_place_of_what_it_replaces() {
        let mut history = History::default();
        history.record(&kept(1, "downloading"));
        history.record(&kept(2, "something else"));
        history.record(&kept(1, "downloaded"));

        // One entry for that sender, not two, and back at the top: it is news
        // again. A file copy counting up would otherwise fill the centre by
        // itself.
        let ids: Vec<u32> = history.entries().iter().map(|n| n.id).collect();
        assert_eq!(ids, vec![1, 2]);
        assert_eq!(history.entries()[0].summary, "downloaded");
    }

    /// An evicted entry is no longer tracked, so its owner row has to go
    /// with it; leaving it is how the map grows for a session that keeps
    /// sending and how a later broadcast goes to the whole bus.
    ///
    /// The popup has already gone here — a message that expired on its own,
    /// which is the ordinary way an entry ages out of the centre.
    #[test]
    fn an_evicted_entry_takes_its_owner_with_it() {
        let owners: Arc<Mutex<HashMap<u32, String>>> = Arc::new(Mutex::new(HashMap::new()));
        for id in 1..=3 {
            owners.lock().unwrap().insert(id, format!(":1.{id}"));
        }
        let mut history = History::default();
        history.set_limit(2);
        history.share_owners(owners.clone());
        for id in 1..=3 {
            history.record(&kept(id, "x"));
            history.popup_ended(id);
        }

        let owners = owners.lock().unwrap();
        assert!(!owners.contains_key(&1), "the evicted id's owner must go");
        assert!(owners.contains_key(&2) && owners.contains_key(&3));
    }

    /// The other half, and the bug a flood used to cause: an entry can leave
    /// the centre while its popup is still on screen — a critical one never
    /// expires, and the shell draws it until the user dismisses it — and the
    /// id is still the sender's. Its `ActionInvoked`/`NotificationClosed` are
    /// addressed through the owner row, and a stranger's close is refused
    /// because of it, so the row has to outlive the record.
    #[test]
    fn an_evicted_entry_whose_popup_is_still_up_keeps_its_owner() {
        let owners: Arc<Mutex<HashMap<u32, String>>> = Arc::new(Mutex::new(HashMap::new()));
        let mut history = History::default();
        history.set_limit(2);
        history.share_owners(owners.clone());
        for id in 1..=3u32 {
            owners.lock().unwrap().insert(id, format!(":1.{id}"));
            history.record(&kept(id, "x"));
        }

        // Id 1 is out of the centre; its popup has not ended.
        let owners_now = owners.lock().unwrap();
        assert!(
            owners_now.contains_key(&1),
            "a popup still on screen keeps its owner row after eviction"
        );
        assert!(
            !may_close(&owners_now, 1, Some(":1.99")),
            "and a stranger still may not close it"
        );
        assert_eq!(
            resolve_id(&AtomicU32::new(4), &owners_now, 1, Some(":1.1")),
            1,
            "its owner still replaces it in place"
        );
        drop(owners_now);

        // The popup ends later. Now nothing holds the id any more — the
        // record left the centre first — so the row goes with it.
        history.popup_ended(1);
        assert!(
            !owners.lock().unwrap().contains_key(&1),
            "the row leaves when the popup does, and not before"
        );
    }

    /// A popup that ends while the centre still holds its record keeps the
    /// row, and a later eviction releases it — the entry is what holds the
    /// ownership while the id is displayed anywhere.
    #[test]
    fn a_popup_that_ends_before_its_entry_keeps_the_row_until_the_entry_goes() {
        let owners: Arc<Mutex<HashMap<u32, String>>> = Arc::new(Mutex::new(HashMap::new()));
        owners.lock().unwrap().insert(1, ":1.2".to_owned());
        owners.lock().unwrap().insert(2, ":1.3".to_owned());
        let mut history = History::default();
        history.set_limit(1);
        history.share_owners(owners.clone());
        for id in 1..=2u32 {
            history.record(&kept(id, "x"));
            history.popup_ended(id);
        }
        // The limit of one evicted id 1 as id 2 arrived; id 2 is still in the
        // centre, and its row stays.
        assert!(owners.lock().unwrap().contains_key(&2));
        assert!(!owners.lock().unwrap().contains_key(&1));
    }

    #[test]
    fn the_oldest_go_when_the_limit_is_reached() {
        let mut history = History::default();
        history.set_limit(2);
        history.record(&kept(1, "one"));
        history.record(&kept(2, "two"));
        history.record(&kept(3, "three"));
        let ids: Vec<u32> = history.entries().iter().map(|n| n.id).collect();
        assert_eq!(ids, vec![3, 2]);
    }

    #[test]
    fn lowering_the_limit_drops_what_is_already_over_it() {
        // The reload case: a configuration that now keeps fewer has to take
        // the oldest away then and there, not wait for them to age out.
        let mut history = History::default();
        for id in 1..=5 {
            history.record(&kept(id, "x"));
        }
        history.set_limit(2);
        assert_eq!(history.entries().len(), 2);
    }

    /// Lowering the limit on reload prunes the dropped entries' owners as
    /// it drops the entries — the same eviction `record` performs, reached
    /// from the configuration side rather than a new notification.
    #[test]
    fn lowering_the_limit_prunes_the_owners_of_what_it_drops() {
        let owners: Arc<Mutex<HashMap<u32, String>>> = Arc::new(Mutex::new(HashMap::new()));
        for id in 1..=3u32 {
            owners.lock().unwrap().insert(id, format!(":1.{id}"));
        }
        let mut history = History::default();
        history.share_owners(owners.clone());
        for id in 1..=3u32 {
            history.record(&kept(id, "x"));
            // Every popup has expired; the records are what the centre holds.
            history.popup_ended(id);
        }
        history.set_limit(1);
        let ids: Vec<u32> = history.entries().iter().map(|n| n.id).collect();
        assert_eq!(ids, vec![3]);
        let owners = owners.lock().unwrap();
        assert!(!owners.contains_key(&1) && !owners.contains_key(&2));
        assert!(owners.contains_key(&3), "the kept entry keeps its owner");
    }

    #[test]
    fn a_limit_of_zero_keeps_nothing_and_empties_what_was_kept() {
        let mut history = History::default();
        history.record(&kept(1, "one"));
        history.set_limit(0);
        assert!(history.entries().is_empty());
        assert!(!history.record(&kept(2, "two")));
        assert!(history.entries().is_empty());
    }

    #[test]
    fn forgetting_says_whether_there_was_anything_to_forget() {
        let mut history = History::default();
        history.record(&kept(1, "one"));
        assert!(history.forget(1));
        // Twice is not an error: a dismissal and an expiry can both land on
        // the same id, and neither is worth a message to the shell.
        assert!(!history.forget(1));
        assert!(!history.clear());
    }

    /// An expiry or a dismissal leaves the notification in the centre — that
    /// is what the centre is — and its owner must survive with it.
    ///
    /// `closed` used to drop the owner unconditionally, and the popup half of
    /// the lifecycle runs through it while the record stays. From then on the
    /// id looked unowned: any process on the bus could close it, its
    /// `ActionInvoked` fell back to broadcasting to every connection, and the
    /// owner's own `replaces_id` no longer resolved.
    #[test]
    fn an_expired_popup_keeps_its_owner_while_the_centre_holds_the_entry() {
        let notifications = Notifications::default();
        // With no bus connection the signals go nowhere, which is what a test
        // wants; the owner map is what these cover.
        notifications
            .owners
            .lock()
            .unwrap()
            .insert(1, ":1.42".to_owned());

        let mut history = History::default();
        history.share_owners(notifications.owners.clone());
        history.record(&kept(1, "still here"));

        // The popup timed out. The centre entry stays; so must the owner.
        notifications.closed(1, CloseReason::Expired);

        let owners = notifications.owners.lock().unwrap();
        assert!(
            owners.get(&1).map(String::as_str) == Some(":1.42"),
            "the owner must live as long as the centre entry does"
        );
        assert!(
            !may_close(&owners, 1, Some(":1.99")),
            "an id still in the centre is not closable by a stranger"
        );
        // And the owner's own replacement still resolves instead of stacking
        // a duplicate.
        let next = Arc::new(AtomicU32::new(2));
        assert_eq!(resolve_id(&next, &owners, 1, Some(":1.42")), 1);
    }

    /// And the other end: a notification that is finished and out of the
    /// centre takes its owner row with it. `forget` and `clear` used to leave
    /// the rows, which the eviction path (`trim`) pruned but these two did
    /// not — and, now, only for ids that are finished: whose popup has ended
    /// as well (see `an_evicted_entry_whose_popup_is_still_up_keeps_its_owner`
    /// for the other side of that rule).
    #[test]
    fn a_finished_notification_taken_out_of_the_centre_takes_its_owner_with_it() {
        let owners: Arc<Mutex<HashMap<u32, String>>> = Arc::new(Mutex::new(HashMap::new()));
        owners.lock().unwrap().insert(1, ":1.2".to_owned());
        owners.lock().unwrap().insert(2, ":1.3".to_owned());

        let mut history = History::default();
        history.share_owners(owners.clone());
        for id in 1..=2u32 {
            history.record(&kept(id, "x"));
            history.popup_ended(id);
        }

        assert!(history.forget(1));
        assert!(
            !owners.lock().unwrap().contains_key(&1),
            "forgetting the entry must forget whose it was"
        );
        assert!(owners.lock().unwrap().contains_key(&2), "the other stays");

        assert!(history.clear());
        assert!(
            !owners.lock().unwrap().contains_key(&2),
            "clearing the centre takes every owner it held with it"
        );
    }

    /// The entry ceiling binds on its own when entries are tiny: past
    /// `MAX_HISTORY_ENTRIES` the oldest go, owners and all, however small
    /// each entry is.
    #[test]
    fn the_entry_cap_evicts_the_oldest_and_prunes_their_owners() {
        let owners: Arc<Mutex<HashMap<u32, String>>> = Arc::new(Mutex::new(HashMap::new()));
        let mut history = History::default();
        history.set_limit(usize::MAX);
        history.share_owners(owners.clone());
        let total = MAX_HISTORY_ENTRIES as u32 + 2;
        for id in 1..=total {
            owners.lock().unwrap().insert(id, format!(":1.{id}"));
            history.record(&kept(id, "x"));
            history.popup_ended(id);
        }
        assert_eq!(history.entries().len(), MAX_HISTORY_ENTRIES);
        let owners = owners.lock().unwrap();
        assert!(!owners.contains_key(&1), "the oldest evicted owner goes");
        assert!(!owners.contains_key(&2), "the second evicted owner goes");
        assert!(owners.contains_key(&total), "the newest owner is untouched");
    }

    /// The byte ceiling evicts the same way the entry one does, and takes
    /// the evicted ids' owners with it: a fat notification must not leave
    /// bookkeeping behind just because the entry count never hit its cap.
    #[test]
    fn the_byte_cap_evicts_the_oldest_and_prunes_their_owners() {
        let owners: Arc<Mutex<HashMap<u32, String>>> = Arc::new(Mutex::new(HashMap::new()));
        let mut history = History::default();
        history.set_limit(usize::MAX);
        history.share_owners(owners.clone());
        for id in 1..=200u32 {
            owners.lock().unwrap().insert(id, format!(":1.{id}"));
            let mut notification = kept(id, "x");
            notification.body = "y".repeat(MAX_BODY);
            assert!(history.record(&notification));
            history.popup_ended(id);
        }
        assert_eq!(
            history.entries().first().map(|n| n.id),
            Some(200),
            "the newest stays"
        );
        let bytes: usize = history.entries().iter().map(notification_bytes).sum();
        assert!(bytes <= MAX_HISTORY_BYTES, "{bytes} bytes kept");
        let owners = owners.lock().unwrap();
        assert!(!owners.contains_key(&1), "the evicted oldest owner goes");
        assert!(owners.contains_key(&200), "the newest owner stays");
    }

    /// Turning the centre off takes every owner it held with it — once the
    /// popups have gone, which is the rule everywhere else. A popup still on
    /// screen is still the sender's, even though the centre keeps no record
    /// of it, so the row is released when the popup ends rather than when the
    /// limit is lowered.
    #[test]
    fn a_zero_limit_takes_every_owner_it_held_with_it() {
        let owners: Arc<Mutex<HashMap<u32, String>>> = Arc::new(Mutex::new(HashMap::new()));
        for id in 1..=3u32 {
            owners.lock().unwrap().insert(id, format!(":1.{id}"));
        }
        let mut history = History::default();
        history.share_owners(owners.clone());
        for id in 1..=3u32 {
            history.record(&kept(id, "x"));
        }
        history.set_limit(0);
        assert!(history.entries().is_empty());
        assert_eq!(
            owners.lock().unwrap().len(),
            3,
            "the popups are still on screen, so their ids are still theirs"
        );
        for id in 1..=3u32 {
            history.popup_ended(id);
        }
        assert!(owners.lock().unwrap().is_empty(), "no popup, no row");
    }

    /// `forget` is idempotent, and it is also the "this id is finished"
    /// signal for ids whose entry is already gone — a zero history limit
    /// never recorded one, or eviction took it earlier — so a stray owner
    /// row goes too rather than waiting for the `MAX_OWNERS` safety net.
    #[test]
    fn forgetting_twice_and_forgetting_a_stray_owner_are_both_quiet() {
        let owners: Arc<Mutex<HashMap<u32, String>>> = Arc::new(Mutex::new(HashMap::new()));
        owners.lock().unwrap().insert(1, ":1.2".to_owned());
        // Id 7's owner row with no entry behind it: the leftover a
        // zero-limit history leaves for every notification it draws.
        owners.lock().unwrap().insert(7, ":1.7".to_owned());
        let mut history = History::default();
        history.share_owners(owners.clone());
        history.record(&kept(1, "one"));
        history.popup_ended(1);
        assert!(history.forget(1));
        assert!(!history.forget(1), "twice is not an error");
        assert!(!history.forget(999), "an id nobody holds");
        assert!(!history.forget(7), "no entry was there to drop");
        let owners = owners.lock().unwrap();
        assert!(!owners.contains_key(&1), "the forgotten entry's owner goes");
        assert!(
            !owners.contains_key(&7),
            "the stray owner row goes with the forget"
        );
    }

    /// After eviction an id whose popup has gone routes nothing: with its
    /// owner row gone, `invoke_action`/`closed` drop the signal instead of
    /// broadcasting it, its old owner's `replaces_id` is a fresh allocation
    /// rather than a resurrection of the evicted slot, and it is closable by
    /// anyone again — while an id still in the centre keeps all three.
    #[test]
    fn an_evicted_id_routes_nothing_and_replaces_nothing() {
        let notifications = Notifications::default();
        let mut history = History::default();
        history.set_limit(2);
        history.share_owners(notifications.owners());
        for id in 1..=3u32 {
            notifications
                .owners
                .lock()
                .unwrap()
                .insert(id, format!(":1.{id}"));
            history.record(&kept(id, "x"));
            history.popup_ended(id);
        }
        let owners = notifications.owners.lock().unwrap();
        assert!(!owners.contains_key(&1), "the evicted id's owner row goes");
        let next = Arc::new(AtomicU32::new(4));
        assert_ne!(
            resolve_id(&next, &owners, 1, Some(":1.1")),
            1,
            "a replacement of an evicted id allocates fresh"
        );
        assert_eq!(
            resolve_id(&next, &owners, 3, Some(":1.3")),
            3,
            "a kept id still replaces in place"
        );
        assert!(
            may_close(&owners, 1, Some(":1.99")),
            "an evicted id is unowned again"
        );
        assert!(
            !may_close(&owners, 3, Some(":1.99")),
            "a kept id is still its owner's alone"
        );
    }

    /// A replacement is one entry and one owner row, moved to the top —
    /// never a second of either. The sender updating its own progress bar
    /// must not grow the bookkeeping it is replacing into.
    #[test]
    fn a_replacement_keeps_one_entry_and_its_one_owner() {
        let owners: Arc<Mutex<HashMap<u32, String>>> = Arc::new(Mutex::new(HashMap::new()));
        owners.lock().unwrap().insert(1, ":1.2".to_owned());
        owners.lock().unwrap().insert(2, ":1.3".to_owned());
        let mut history = History::default();
        history.share_owners(owners.clone());
        history.record(&kept(1, "downloading"));
        history.record(&kept(2, "something else"));
        history.record(&kept(1, "downloaded"));
        let ids: Vec<u32> = history.entries().iter().map(|n| n.id).collect();
        assert_eq!(ids, vec![1, 2]);
        assert_eq!(history.entries()[0].summary, "downloaded");
        let owners = owners.lock().unwrap();
        assert_eq!(owners.len(), 2, "no duplicate row for the replacement");
        assert_eq!(owners.get(&1).map(String::as_str), Some(":1.2"));
    }

    /// Eviction pruning must survive a poisoned owner lock. Every other
    /// site that touches the map recovers the inner value
    /// (`lock_unpoisoned`); a panic elsewhere must not silently turn
    /// pruning off for the rest of the session.
    #[test]
    fn eviction_prunes_owners_even_from_a_poisoned_lock() {
        let owners: Arc<Mutex<HashMap<u32, String>>> = Arc::new(Mutex::new(HashMap::new()));
        owners.lock().unwrap().insert(1, ":1.2".to_owned());
        let poisoned = owners.clone();
        let handle = std::thread::spawn(move || {
            let _guard = poisoned.lock().unwrap();
            panic!("poison the owner lock on purpose");
        });
        assert!(handle.join().is_err(), "the poisoning thread panicked");
        let mut history = History::default();
        history.share_owners(owners.clone());
        history.record(&kept(1, "one"));
        history.popup_ended(1);
        assert!(history.forget(1));
        assert!(
            !crate::dbus_util::lock_unpoisoned(&owners).contains_key(&1),
            "the owner row goes even though the lock was poisoned"
        );
    }

    /// The order the close and action handlers take: tell the sender
    /// first, then note the popup gone, then forget. `closed` does not take
    /// the owner row itself, and `popup_ended`/`forget` do — reversed, the
    /// signal would find no owner and be dropped instead of delivered.
    #[test]
    fn closed_reports_while_the_owner_is_still_there_then_forget_takes_it() {
        let notifications = Notifications::default();
        notifications
            .owners
            .lock()
            .unwrap()
            .insert(1, ":1.42".to_owned());
        let mut history = History::default();
        history.share_owners(notifications.owners.clone());
        history.record(&kept(1, "one"));
        notifications.closed(1, CloseReason::ByRequest);
        assert!(
            notifications.owners.lock().unwrap().contains_key(&1),
            "closing itself takes no owner row"
        );
        // The popup is gone, but the centre still holds the record: the row
        // stays for that, and only the `forget` below lets it go.
        history.popup_ended(1);
        assert!(
            notifications.owners.lock().unwrap().contains_key(&1),
            "the popup ending alone takes no row while the centre holds it"
        );
        assert!(history.forget(1));
        assert!(
            !notifications.owners.lock().unwrap().contains_key(&1),
            "forgetting takes the row, after the report"
        );
    }

    #[test]
    fn a_stamp_is_carried_through() {
        // What the centre draws a time from. A popup does not need one; a list
        // of messages with no times on it is a list nobody can place.
        let mut history = History::default();
        history.record(&kept(1, "one"));
        assert_eq!(history.entries()[0].at, 1_700_000_000);
    }

    #[test]
    fn actions_pair_up_into_buttons() {
        let flat = vec![
            "default".to_owned(),
            "Open".to_owned(),
            "reply".to_owned(),
            "Reply".to_owned(),
        ];
        let actions = parse_actions(&flat);
        assert_eq!(actions.len(), 2);
        assert_eq!(actions[0].key, "default");
        assert_eq!(actions[0].label, "Open");
        assert_eq!(actions[1].key, "reply");
    }

    #[test]
    fn a_key_with_no_label_is_dropped() {
        // A button with no text is a button nobody can use, and senders do get
        // this wrong.
        let flat = vec!["default".to_owned(), "Open".to_owned(), "orphan".to_owned()];
        let actions = parse_actions(&flat);
        assert_eq!(
            actions.len(),
            1,
            "the orphan should not have become a button"
        );
    }

    #[test]
    fn no_actions_is_not_an_error() {
        assert!(parse_actions(&[]).is_empty());
    }

    /// A server with nowhere to send, for the id allocation alone.
    fn server() -> (
        Server,
        smithay::reexports::calloop::channel::Channel<Message>,
    ) {
        // Roomy on purpose: these tests never drain the channel, and what
        // they cover is id allocation rather than the delivery ceiling.
        server_with_capacity(64)
    }

    fn server_with_capacity(
        capacity: usize,
    ) -> (
        Server,
        smithay::reexports::calloop::channel::Channel<Message>,
    ) {
        let (sender, channel) = smithay::reexports::calloop::channel::sync_channel(capacity);
        let server = Server {
            sender,
            next: Arc::new(AtomicU32::new(1)),
            owners: Arc::new(Mutex::new(HashMap::new())),
            default_sound: Arc::new(Mutex::new(None)),
            retained: Arc::new(Mutex::new(true)),
            // No sound server under a test runner, and none wanted: these
            // cover id allocation. What plays is [`sound`]'s, tested directly.
            player: None,
        };
        (server, channel)
    }

    /// A header for a local call, with or without a sender on it.
    ///
    /// The bus stamps the real one on when the message arrives; building one
    /// here is what lets these tests exercise ownership without a bus. The
    /// message leaks so the header can borrow from it for `'static`.
    fn header(sender: Option<&str>) -> zbus::message::Header<'static> {
        let mut builder = zbus::Message::method_call("/org/freedesktop/Notifications", "Notify");
        if let Some(sender) = sender {
            builder = builder.sender(sender);
        }
        let builder = builder.build(&()).expect("a message to hang a header off");
        Box::leak(Box::new(builder)).header()
    }

    fn notify_as(server: &Server, replaces_id: u32, sender: Option<&str>) -> u32 {
        server
            .notify(
                "test".to_owned(),
                replaces_id,
                String::new(),
                "summary".to_owned(),
                String::new(),
                Vec::new(),
                HashMap::new(),
                -1,
                header(sender),
            )
            // The channel is alive under a test runner; delivery is what the
            // error return is for, and id allocation is what these cover.
            .expect("the compositor side of the channel is alive")
    }

    fn notify(server: &Server, replaces_id: u32) -> u32 {
        notify_as(server, replaces_id, None)
    }

    /// A client that outruns the desktop must be told, not queued for; the
    /// channel is the only thing between it and the compositor's heap.
    #[test]
    fn a_full_delivery_queue_is_refused_rather_than_stored() {
        let (server, _channel) = server_with_capacity(1);
        assert_eq!(notify(&server, 0), 1, "the first one fits");
        let refused = server.notify(
            "test".to_owned(),
            0,
            String::new(),
            "summary".to_owned(),
            String::new(),
            Vec::new(),
            HashMap::new(),
            -1,
            header(None),
        );
        assert!(
            matches!(refused, Err(zbus::fdo::Error::Failed(_))),
            "the second add has to be refused: {refused:?}"
        );
    }

    /// A refused notification leaves no owner row behind. The row goes in
    /// before the delivery now, so the refusal has to put the map back: a row
    /// left for an id the compositor never heard of is one only the
    /// `MAX_OWNERS` safety net would ever reap.
    #[test]
    fn a_refused_notification_leaves_no_owner_row() {
        let (server, _channel) = server_with_capacity(1);
        assert_eq!(notify_as(&server, 0, Some(":1.2")), 1);
        let refused = server.notify(
            "test".to_owned(),
            0,
            String::new(),
            "summary".to_owned(),
            String::new(),
            Vec::new(),
            HashMap::new(),
            -1,
            header(Some(":1.3")),
        );
        assert!(refused.is_err(), "the second add has to be refused");
        let owners = server.owners.lock().unwrap();
        assert!(!owners.contains_key(&2), "the refused id owns nothing");
        assert_eq!(
            owners.get(&1).map(String::as_str),
            Some(":1.2"),
            "and the delivered one is untouched"
        );
    }

    /// A refused replacement keeps the row the replacement was going to
    /// overwrite: the id belongs to its owner either way, and the failed
    /// `Notify` changed nothing about the notification already on screen.
    #[test]
    fn a_refused_replacement_keeps_the_owner_it_had() {
        let (server, _channel) = server_with_capacity(1);
        assert_eq!(notify_as(&server, 0, Some(":1.2")), 1);
        // The queue is full, so this replacement never reaches the compositor.
        let refused = server.notify(
            "test".to_owned(),
            1,
            String::new(),
            "updated".to_owned(),
            String::new(),
            Vec::new(),
            HashMap::new(),
            -1,
            header(Some(":1.2")),
        );
        assert!(refused.is_err(), "the replacement has to be refused");
        assert_eq!(
            server.owners.lock().unwrap().get(&1).map(String::as_str),
            Some(":1.2"),
            "the owner of the id is exactly who it was before the refusal"
        );
    }

    /// The owner row is in place before the compositor can see the
    /// notification at all.
    ///
    /// This is the race the delivery order fixes: the compositor is another
    /// thread, and it may draw the popup, have the user act on it, and emit
    /// `ActionInvoked`/`NotificationClosed` the instant the message is in the
    /// channel. Every one of those reads this map, so the row has to be there
    /// first — it is, because the insert happens-before the send that the
    /// receiver's `recv` synchronises with.
    #[test]
    fn the_owner_row_is_in_place_before_the_notification_is_delivered() {
        let (server, channel) = server();
        let owners = server.owners.clone();
        let seen = std::thread::spawn(move || {
            let mut seen: Vec<(u32, bool)> = Vec::new();
            while let Ok(message) = channel.recv() {
                let Message::Add(notification) = message else {
                    continue;
                };
                let owned =
                    crate::dbus_util::lock_unpoisoned(&owners).contains_key(&notification.id);
                seen.push((notification.id, owned));
                if seen.len() == 2 {
                    break;
                }
            }
            seen
        });

        assert_eq!(notify_as(&server, 0, Some(":1.2")), 1);
        assert_eq!(notify_as(&server, 1, Some(":1.2")), 1);

        let seen = seen.join().expect("the receiver thread");
        assert_eq!(
            seen,
            vec![(1, true), (1, true)],
            "each delivery arrived with its owner already recorded"
        );
    }

    #[test]
    fn a_replaced_notification_keeps_its_id() {
        let (server, _channel) = server();
        assert_eq!(notify(&server, 0), 1);
        assert_eq!(notify(&server, 1), 1, "a replacement updates in place");
    }

    #[test]
    fn an_id_a_sender_chose_is_never_handed_out_again() {
        // Both ends allocate ids. A `replaces_id` honoured without moving the
        // counter past it came back later as a fresh id, and then two live
        // notifications had one id — dismissing either closed the other.
        let (server, _channel) = server();
        assert_eq!(notify(&server, 7), 7);
        let fresh = notify(&server, 0);
        assert!(fresh > 7, "the counter should be past 7, not at {fresh}");
    }

    /// The counter wraps, and the id after `u32::MAX` must be neither zero —
    /// the protocol's "allocate me one", which a sender would read as no
    /// handle at all — nor one that is still live, which would be two
    /// notifications under one handle.
    #[test]
    fn a_wrapped_counter_skips_zero_and_every_id_still_held() {
        let mut owners = HashMap::new();
        owners.insert(1u32, ":1.1".to_owned());
        let next = AtomicU32::new(u32::MAX);
        assert_eq!(
            resolve_id(&next, &owners, 0, None),
            u32::MAX,
            "the last id of the cycle is a real one"
        );
        assert_eq!(
            resolve_id(&next, &owners, 0, None),
            2,
            "the wrap skipped zero and the live id 1"
        );
    }

    #[test]
    fn a_replacement_of_an_older_id_does_not_rewind_the_counter() {
        let (server, _channel) = server();
        assert_eq!(notify(&server, 7), 7);
        assert_eq!(notify(&server, 2), 2);
        assert!(notify(&server, 0) > 7, "fetch_max, not a store");
    }

    /// Replacement is the owner's alone. A sender that guesses another
    /// application's id gets a fresh notification of its own — and the id it
    /// tried to take stays where it was.
    #[test]
    fn a_stranger_cannot_replace_another_application_s_notification() {
        let (server, _channel) = server();
        assert_eq!(notify_as(&server, 0, Some(":1.2")), 1);
        // The owner replaces its own; the stranger does not.
        assert_eq!(notify_as(&server, 1, Some(":1.2")), 1);
        assert_ne!(notify_as(&server, 1, Some(":1.9")), 1);
        assert_eq!(
            server.owners.lock().unwrap().get(&1).map(String::as_str),
            Some(":1.2")
        );
    }

    /// An id nobody holds is not trusted either: a fresh one is allocated,
    /// which is mako's rule — a sender may only replace what it owns.
    #[test]
    fn an_unknown_replaces_id_is_a_fresh_notification() {
        let (server, _channel) = server();
        assert_ne!(notify_as(&server, 9, Some(":1.2")), 9);
    }

    /// Refusing the hijack must not disturb the counter: fresh ids keep
    /// coming one after another, and the refused id is never handed out as
    /// if it were fresh while its owner's notification is still live.
    #[test]
    fn a_refused_replaces_id_does_not_disturb_allocation() {
        let (server, _channel) = server();
        assert_eq!(notify_as(&server, 0, Some(":1.2")), 1);
        // A stranger guessing high: refused, and the counter does not jump.
        notify_as(&server, 4_000_000_000, Some(":1.9"));
        assert_eq!(notify_as(&server, 0, Some(":1.3")), 3);
    }

    /// Closing is the owner's alone, and an unowned id stays closable by
    /// anyone, which is what it was before owners were tracked at all.
    #[test]
    fn close_is_the_owner_s_alone() {
        let mut owners = HashMap::new();
        owners.insert(4u32, ":1.2".to_owned());
        assert!(may_close(&owners, 4, Some(":1.2")));
        assert!(!may_close(&owners, 4, Some(":1.9")));
        assert!(may_close(&owners, 5, Some(":1.9")), "an unknown id");
        assert!(may_close(&owners, 4, None), "no sender to check against");

        // And through the server itself, end to end: a stranger's close is
        // refused without error and the compositor never hears of it, while
        // the owner's own close goes through.
        let (server, channel) = server();
        notify_as(&server, 0, Some(":1.2"));
        // The notify above put its notification on the channel; that much was
        // supposed to arrive, so it is drained before the closes are judged.
        while let Ok(message) = channel.try_recv() {
            assert!(
                matches!(message, Message::Add(_)),
                "only the notification itself was meant to be in flight"
            );
        }
        server
            .close_notification(1, header(Some(":1.9")))
            .expect("a silent refusal is not an error");
        assert!(
            matches!(
                channel.try_recv(),
                Err(std::sync::mpsc::TryRecvError::Empty)
            ),
            "nothing reached the compositor"
        );
        server
            .close_notification(1, header(Some(":1.2")))
            .expect("the owner may close");
        assert!(matches!(channel.try_recv(), Ok(Message::Close(1))));
    }

    #[test]
    fn urgency_defaults_to_normal() {
        // Absent means normal, per the specification — not zero, which is low
        // and would make every notification from a well-behaved sender quiet.
        assert_eq!(urgency(&HashMap::new()), 1);
    }

    #[test]
    fn urgency_is_read_from_the_hint() {
        let mut hints = HashMap::new();
        hints.insert("urgency".to_owned(), zbus::OwnedVariant::from(2u8));
        assert_eq!(urgency(&hints), 2);
    }

    /// The configured default, for the tests that check it is or is not used.
    fn default_sound() -> Option<crate::sound::Sound> {
        Some(crate::sound::Sound::File("/sounds/bark.ogg".to_owned()))
    }

    fn hints(pairs: &[(&str, zbus::OwnedVariant)]) -> HashMap<String, zbus::OwnedVariant> {
        pairs
            .iter()
            .map(|(key, value)| ((*key).to_owned(), value.try_clone().unwrap()))
            .collect()
    }

    #[test]
    fn a_notification_with_no_sound_hints_plays_the_configured_one() {
        // Which is almost every notification on a desktop: `notify-send` sets
        // none of these.
        assert_eq!(sound(&HashMap::new(), default_sound()), default_sound());
    }

    #[test]
    fn no_hints_and_no_default_is_silence() {
        assert_eq!(sound(&HashMap::new(), None), None);
    }

    #[test]
    fn a_sound_file_hint_is_played_instead_of_the_default() {
        let hints = hints(&[(
            "sound-file",
            zbus::OwnedVariant::from(zbus::Str::from("/sounds/chime.ogg")),
        )]);
        assert_eq!(
            sound(&hints, default_sound()),
            Some(crate::sound::Sound::File("/sounds/chime.ogg".to_owned()))
        );
    }

    #[test]
    fn a_sound_name_hint_is_played_instead_of_the_default() {
        let hints = hints(&[(
            "sound-name",
            zbus::OwnedVariant::from(zbus::Str::from("message-new-instant")),
        )]);
        assert_eq!(
            sound(&hints, default_sound()),
            Some(crate::sound::Sound::Name("message-new-instant".to_owned()))
        );
    }

    #[test]
    fn a_file_hint_wins_over_a_name_hint() {
        // The specification gives no order. A path always resolves; a name
        // resolves against whatever theme is installed, so preferring the name
        // would turn a sender that helpfully sent both into silence.
        let hints = hints(&[
            (
                "sound-file",
                zbus::OwnedVariant::from(zbus::Str::from("/sounds/chime.ogg")),
            ),
            (
                "sound-name",
                zbus::OwnedVariant::from(zbus::Str::from("bell")),
            ),
        ]);
        assert_eq!(
            sound(&hints, None),
            Some(crate::sound::Sound::File("/sounds/chime.ogg".to_owned()))
        );
    }

    #[test]
    fn suppress_sound_silences_the_configured_default() {
        // The whole point of the hint: the sender is playing its own, and a
        // server that plays anyway is two sounds for one event.
        let hints = hints(&[("suppress-sound", zbus::OwnedVariant::from(true))]);
        assert_eq!(sound(&hints, default_sound()), None);
    }

    #[test]
    fn suppress_sound_silences_a_sound_the_sender_itself_named() {
        // Senders do send both — a library sets `sound-name` and the
        // application then asks for quiet.
        let hints = hints(&[
            ("suppress-sound", zbus::OwnedVariant::from(true)),
            (
                "sound-name",
                zbus::OwnedVariant::from(zbus::Str::from("bell")),
            ),
        ]);
        assert_eq!(sound(&hints, None), None);
    }

    #[test]
    fn suppress_sound_set_false_leaves_the_sound_alone() {
        let hints = hints(&[("suppress-sound", zbus::OwnedVariant::from(false))]);
        assert_eq!(sound(&hints, default_sound()), default_sound());
    }

    #[test]
    fn a_suppress_sound_sent_as_an_integer_still_reads() {
        // As with urgency: the specification says boolean and senders send
        // integers. Refusing means a sender that asked for silence gets two
        // sounds, which is the failure the hint exists to prevent.
        let hints = hints(&[("suppress-sound", zbus::OwnedVariant::from(1u32))]);
        assert_eq!(sound(&hints, default_sound()), None);
    }

    #[test]
    fn a_sound_hint_of_the_wrong_type_falls_back_rather_than_failing() {
        // A number where a path belongs is a broken sender, not a reason to
        // drop the notification's sound entirely.
        let hints = hints(&[("sound-file", zbus::OwnedVariant::from(7u32))]);
        assert_eq!(sound(&hints, default_sound()), default_sound());
    }

    #[test]
    fn an_urgency_sent_as_the_wrong_integer_still_reads() {
        // The specification says a byte. Senders have been seen using u32, and
        // refusing would silently make every one of their notifications
        // normal.
        let mut hints = HashMap::new();
        hints.insert("urgency".to_owned(), zbus::OwnedVariant::from(2u32));
        assert_eq!(urgency(&hints), 2);
    }

    #[test]
    fn an_urgency_above_critical_is_clamped_to_critical() {
        // Only 0, 1 and 2 mean anything — the shell styles exactly those
        // three — so 255 read back as 255 was an unstyled popup the shell
        // treated as critical (never expiring) on top of that.
        let mut hints = HashMap::new();
        hints.insert("urgency".to_owned(), zbus::OwnedVariant::from(255u8));
        assert_eq!(urgency(&hints), 2);
        let mut hints = HashMap::new();
        hints.insert("urgency".to_owned(), zbus::OwnedVariant::from(200u32));
        assert_eq!(urgency(&hints), 2);
    }

    /// Every unbounded string a D-Bus sender chose reaches the compositor
    /// capped, and no sender can make the action list grow past its entry cap.
    #[test]
    fn a_notification_is_capped_before_it_leaves_the_bus_thread() {
        let (server, channel) = server();
        let actions: Vec<String> = (0..MAX_ACTIONS * 2)
            .map(|i| format!("{i}").repeat(1024))
            .collect();
        server
            .notify(
                "a".repeat(MAX_APP_NAME * 2),
                0,
                "i".repeat(MAX_ART_URL * 2),
                "s".repeat(MAX_SUMMARY * 2),
                "é".repeat(MAX_BODY),
                actions,
                HashMap::new(),
                -1,
                header(None),
            )
            .expect("the channel is alive");

        let Message::Add(notification) = channel.try_recv().expect("a notification") else {
            panic!("expected the add");
        };
        assert!(notification.app_name.len() <= MAX_APP_NAME);
        assert!(notification.icon.len() <= MAX_ART_URL);
        assert!(notification.summary.len() <= MAX_SUMMARY);
        assert!(notification.body.len() <= MAX_BODY);
        assert_eq!(notification.actions.len(), MAX_ACTIONS);
        for action in &notification.actions {
            assert!(action.key.len() <= MAX_ACTION_KEY);
            assert!(action.label.len() <= MAX_ACTION_LABEL);
        }
    }

    /// The history is bounded in bytes as well as entries: a configuration
    /// that asks for more than [`MAX_HISTORY_ENTRIES`] or a sender that
    /// maximises every field still cannot make one republish carry an
    /// unbounded snapshot.
    #[test]
    fn the_history_is_bounded_by_bytes_not_only_by_its_limit() {
        let mut history = History::default();
        history.set_limit(usize::MAX);
        for id in 1..=1000u32 {
            let mut notification = kept(id, "x");
            notification.body = "y".repeat(MAX_BODY);
            assert!(history.record(&notification));
        }
        assert!(history.entries().len() <= MAX_HISTORY_ENTRIES);
        let bytes: usize = history.entries().iter().map(notification_bytes).sum();
        assert!(bytes <= MAX_HISTORY_BYTES, "{bytes} bytes kept");

        // Newest first: the cap takes the oldest away, not the new one.
        assert_eq!(history.entries().first().map(|n| n.id), Some(1000));
        assert!(history.entries().last().is_some_and(|n| n.id > 1));
    }

    // -- Capabilities -----------------------------------------------------
    //
    // `GetCapabilities` is a promise a sender acts on before sending: it
    // strips markup it otherwise would have sent, drops its own reminding
    // icon when `persistence` is claimed, and stays silent when `sound` is
    // claimed and `suppress-sound` is set. Each test below pins one answer
    // to the behaviour behind it.

    /// The unconditional claims: `actions` because `parse_actions` turns the
    /// flat list into buttons the shell draws and `invoke_action` answers
    /// them; `body` because the shell draws the body text. No
    /// `body-markup`: both popup and centre assign `textContent`, so markup
    /// would arrive as literal tags.
    #[test]
    fn capabilities_claim_actions_and_plain_text_body_only() {
        let (server, _channel) = server();
        let capabilities = server.get_capabilities();
        assert!(capabilities.contains(&"actions".to_owned()));
        assert!(capabilities.contains(&"body".to_owned()));
        assert!(
            !capabilities.contains(&"body-markup".to_owned()),
            "the shell renders the body with textContent, never markup"
        );
        assert!(
            !capabilities.contains(&"body-images".to_owned()),
            "there is nowhere an image in a body could be drawn"
        );
        assert!(
            !capabilities.contains(&"body-hyperlinks".to_owned()),
            "body text is drawn, not linked"
        );
        assert!(
            !capabilities.contains(&"action-icons".to_owned()),
            "action buttons are labelled with text"
        );
        assert!(
            !capabilities.contains(&"icon-static".to_owned())
                && !capabilities.contains(&"icon-multi".to_owned()),
            "the app icon is carried to the shell but never drawn"
        );
    }

    /// A server with no player must not claim `sound`: a sender that sets
    /// `suppress-sound` on that claim and plays its own would go silent on
    /// a machine with no sound server at all.
    #[test]
    fn capabilities_omit_sound_without_a_player() {
        let (server, _channel) = server();
        assert!(
            !server.get_capabilities().contains(&"sound".to_owned()),
            "no player, no sound claim"
        );
    }

    /// A server whose history keeps nothing must not claim `persistence`:
    /// a client that trusts it drops its own reminding function, and with
    /// `notifications.history: 0` nothing here is retained after the popup.
    #[test]
    fn capabilities_omit_persistence_when_the_history_keeps_nothing() {
        let notifications = Notifications::default();
        notifications.set_history_limit(0);
        assert!(
            !*crate::dbus_util::lock_unpoisoned(&notifications.retained),
            "a zero limit turns retention off"
        );

        let (sender, _channel) = smithay::reexports::calloop::channel::sync_channel::<Message>(64);
        let server = Server {
            sender,
            next: Arc::new(AtomicU32::new(1)),
            owners: Arc::new(Mutex::new(HashMap::new())),
            default_sound: Arc::new(Mutex::new(None)),
            retained: notifications.retained.clone(),
            player: None,
        };
        assert!(
            !server
                .get_capabilities()
                .contains(&"persistence".to_owned()),
            "retention off means no persistence claim"
        );

        // And the claim comes back with the history.
        notifications.set_history_limit(DEFAULT_HISTORY);
        assert!(server
            .get_capabilities()
            .contains(&"persistence".to_owned()));
    }

    /// The default session retains: with the default limit the history
    /// keeps notifications past the popup, which is what `persistence`
    /// promises.
    #[test]
    fn capabilities_claim_persistence_by_default() {
        let (server, _channel) = server();
        assert!(
            server
                .get_capabilities()
                .contains(&"persistence".to_owned()),
            "the default history retains what was notified"
        );
        // And it is real retention, not only the claim: the same history
        // keeps the record the centre shows.
        let mut history = History::default();
        assert!(history.record(&kept(1, "kept")));
        assert_eq!(history.entries().len(), 1);
    }

    /// `sound` is claimed exactly when a player exists, which is also the
    /// condition under which `notify` plays `sound-file`/`sound-name` and
    /// honours `suppress-sound`. A `Server` holding a `Some` player is the
    /// claim's premise; the hints behind it are pinned here directly.
    #[test]
    fn capabilities_claim_sound_only_with_a_player() {
        // `Player::for_run(true)` is `None` by construction, and a headless
        // session is exactly one with nothing to play through: the claim
        // and the player stand or fall together.
        assert!(crate::sound::Player::for_run(true).is_none());
        let (server, _channel) = server();
        assert!(
            !server.get_capabilities().contains(&"sound".to_owned()),
            "no player, no sound claim"
        );
        // The hints behind the claim, directly: a file is played, a name is
        // played, and suppress silences even a sender-named sound.
        let file = hints(&[(
            "sound-file",
            zbus::OwnedVariant::from(zbus::Str::from("/sounds/chime.ogg")),
        )]);
        assert_eq!(
            sound(&file, None),
            Some(crate::sound::Sound::File("/sounds/chime.ogg".to_owned()))
        );
        let suppressed = hints(&[
            (
                "sound-file",
                zbus::OwnedVariant::from(zbus::Str::from("/sounds/chime.ogg")),
            ),
            ("suppress-sound", zbus::OwnedVariant::from(true)),
        ]);
        assert_eq!(sound(&suppressed, None), None);
    }

    /// Every claim is a standard capability or an `x-` vendor extension:
    /// the specification allows nothing else, and a stray word would be a
    /// capability no client understands.
    #[test]
    fn every_capability_is_a_standard_name() {
        const STANDARD: &[&str] = &[
            "action-icons",
            "actions",
            "body",
            "body-hyperlinks",
            "body-images",
            "body-markup",
            "icon-multi",
            "icon-static",
            "persistence",
            "sound",
        ];
        let (server, _channel) = server();
        for capability in server.get_capabilities() {
            assert!(
                STANDARD.contains(&capability.as_str()) || capability.starts_with("x-"),
                "{capability:?} is not a standard capability"
            );
            assert!(
                !capability.contains(' '),
                "capability names contain no spaces"
            );
        }
    }
}
