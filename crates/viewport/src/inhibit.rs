use crate::dbus::sync::connection::BuildBlocking as _;
use crate::dbus::sync::ObjectServerExt as _;
// SPDX-License-Identifier: GPL-3.0-or-later
//
// Keeping the screen awake for the programs that ask over D-Bus.
//
// `idle-inhibit-v1` is honoured already (see `refresh_idle_inhibit` in
// state.rs), and it is not the interface anything actually uses. A browser
// playing video, a video player, a presentation tool: all of them inhibit over
// the session bus, because that is the interface that existed before Wayland
// and the one every toolkit already had code for. Firefox holds
// `org.freedesktop.ScreenSaver`; anything sandboxed holds
// `org.freedesktop.portal.Inhibit`, which the frontend hands to a backend —
// this one. With neither answered, a film on this desktop is watched with the
// screen blanking under it, and the fix a user finds is to turn the idle
// policy off for everything.
//
// So both are answered here, and both end in the same place: one registry,
// read by the idle timer while the policy is on or a hold exists. What the two
// interfaces disagree about
// is only how a hold is named — a cookie for the screensaver interface, a
// request object on the bus for the portal — and how it ends.
//
// **A hold has to end when its owner dies.** A player killed mid-film never
// calls `UnInhibit`, and a compositor that waited for one would keep the
// screens lit until the session ended, with nothing on screen to say why. The
// bus says exactly when a connection goes, so every hold records the unique
// name that took it and `watch_owners` drops the lot when that name leaves.
// This is the same reasoning — and the same shape — as
// `screencast::portal::watch_frontend`.
//
// It runs on a connection of its own with a thread behind it, like every other
// bus service here: zbus wants an async runtime and this loop is GLib with
// calloop nested inside it.

use crate::dbus::sync::NameRequestExt as _;
use crate::dbus_util::Deadline;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use zbus::{ObjectPath, OwnedObjectPath, OwnedVariant};

use crate::text::truncate;

/// The most an `application_name` may contribute.
const MAX_APP: usize = 256;
/// The most a `reason_for_inhibit` may contribute.
const MAX_REASON: usize = 1024;
/// The most holds kept across both interfaces at once.
///
/// Every hold is a screen held awake, and `Inhibit` is a method any session
/// peer can call in a loop. A ceiling is not a working limit — a session with
/// this many films playing is not one whose idle policy matters any more — it
/// is what stops a peer from growing this table without bound.
const MAX_HOLDS: usize = 256;
/// The most holds one bus name may take.
///
/// A well-behaved client holds one — the film, the presentation, the download —
/// and a peer looping `Inhibit` is distinguishable from one that is really
/// watching something well before this.
const MAX_HOLDS_PER_OWNER: usize = 16;

/// The frontend every `org.freedesktop.impl.portal.*` call has to come from.
const FRONTEND_NAME: &str = "org.freedesktop.portal.Desktop";

/// The name a screensaver holds, which is what a browser looks for.
const SCREENSAVER_NAME: &str = "org.freedesktop.ScreenSaver";

/// Where the interface is served.
///
/// Both paths, because both are in use. The specification says the first;
/// GNOME has always also answered at the second, so a good deal of software
/// asks there — Firefox tries `/ScreenSaver` when the freedesktop path fails.
/// Serving one object at two paths costs nothing and turns a whole class of
/// "it works on GNOME" into "it works".
const SCREENSAVER_PATHS: [&str; 2] = ["/org/freedesktop/ScreenSaver", "/ScreenSaver"];

/// The portal flag that means "do not let the session go idle".
///
/// The others in the same word are 1 (logging out), 2 (switching user) and 4
/// (suspending). This compositor cannot honour those: it does not own the
/// logout, and the only suspend it performs is the lid's. A hold that names
/// them is kept anyway — see `PortalInhibit::inhibit` for why refusing would
/// be worse.
const INHIBIT_IDLE: u32 = 8;

/// What the bus thread tells the compositor.
///
/// Only the one thing, because the registry itself is shared: the idle timer
/// reads it directly on its tick (`refresh_idle_inhibit`), so a hold taken or
/// released needs no message at all. What cannot be read out of a table is
/// somebody saying they are there.
#[derive(Debug)]
pub enum Message {
    /// `SimulateUserActivity`: treat this as though somebody had touched the
    /// machine.
    Activity,
}

/// One hold, by whoever took it.
#[derive(Debug, Clone)]
struct Held {
    /// The unique bus name that asked. What a hold is released against, and
    /// what it dies with.
    owner: Option<String>,
    /// What the application called itself, for the log — a screen that will
    /// not blank is a question, and the answer is a name.
    app: String,
    reason: String,
}

#[derive(Debug, Default)]
struct Inner {
    /// The last cookie handed out. Cookies are never reused within a session.
    next: u32,
    /// Holds taken over `org.freedesktop.ScreenSaver`, by cookie.
    cookies: HashMap<u32, Held>,
    /// Holds taken through the portal, by the request handle that ends them.
    requests: HashMap<OwnedObjectPath, Held>,
    /// The portal connection, once there is one, so a request abandoned by a
    /// dead frontend can be taken off the bus as well as out of this table.
    portal: Option<crate::dbus::sync::Connection>,
}

/// Everything holding idle off, shared between the two interfaces.
#[derive(Clone, Default)]
pub struct Registry(Arc<Mutex<Inner>>, Arc<AtomicBool>);

/// One row, with the client's own strings bounded before they are stored or
/// logged.
fn held(owner: Option<String>, app: &str, reason: &str) -> Held {
    Held {
        owner,
        app: truncate(app, MAX_APP, "inhibit application name"),
        reason: truncate(reason, MAX_REASON, "inhibit reason"),
    }
}

/// How many holds this owner already has, across both interfaces.
fn held_by(inner: &Inner, owner: Option<&str>) -> usize {
    inner
        .cookies
        .values()
        .chain(inner.requests.values())
        .filter(|held| held.owner.as_deref() == owner)
        .count()
}

impl Registry {
    /// The table, without letting a panic somewhere else take the idle path
    /// down with it.
    ///
    /// A bus thread takes and releases holds while the compositor's own thread
    /// reads `inhibited()` on every idle tick. If a panic in one of those bus
    /// handlers poisoned the mutex, `unwrap()` here would be a compositor
    /// crash caused by a client, which is the one outcome a table read must not
    /// have.
    fn inner(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Whether anything at all is holding idle off.
    pub fn inhibited(&self) -> bool {
        let inner = self.inner();
        !inner.cookies.is_empty() || !inner.requests.is_empty()
    }

    /// Take a hold and name it with a cookie.
    ///
    /// Zero comes back when the ceiling is reached: cookies start at one, so a
    /// client that gets it has no hold to release and cannot mistake it for
    /// somebody else's.
    fn hold(&self, owner: Option<String>, app: &str, reason: &str) -> u32 {
        let mut inner = self.inner();
        // The ceiling is checked *before* the counter moves: a refused hold
        // spends nothing. Advancing first let a client hammering a full table
        // push `next` round the whole `u32` space and back onto a cookie
        // somebody has been holding for months — which the insert below then
        // overwrote, and the old holder's release released the newcomer's
        // hold instead.
        if inner.cookies.len() + inner.requests.len() >= MAX_HOLDS
            || held_by(&inner, owner.as_deref()) >= MAX_HOLDS_PER_OWNER
        {
            tracing::debug!("inhibit: refusing a hold from {owner:?}: the ceiling is reached");
            return 0;
        }
        // Zero is the value a client that never got one has, so cookies start
        // at one and a zero handed back is always this compositor's fault
        // rather than an ambiguity. And the wrap skips values already in the
        // table: a cookie that lives for the session sits where `next`
        // arrives back at, and taking the row would turn the old holder's
        // release into the newcomer's.
        let cookie = loop {
            inner.next = inner.next.wrapping_add(1).max(1);
            if !inner.cookies.contains_key(&inner.next) {
                break inner.next;
            }
        };
        inner.cookies.insert(cookie, held(owner, app, reason));
        cookie
    }

    /// Release a hold, if the caller is the one that took it.
    ///
    /// Checked rather than trusted: a cookie is a small integer on a bus every
    /// process in the session can reach, and one program guessing another's
    /// would turn the screen off in the middle of somebody's film.
    fn release(&self, cookie: u32, owner: Option<&str>) -> Option<Held> {
        let mut inner = self.inner();
        let held = inner.cookies.get(&cookie)?;
        if held.owner.as_deref() != owner {
            tracing::warn!(
                "inhibit: {owner:?} tried to release cookie {cookie}, which belongs to {:?}",
                held.owner
            );
            return None;
        }
        inner.cookies.remove(&cookie)
    }

    /// The stored row for a cookie, for logging it after the fact.
    fn held_for(&self, cookie: u32) -> Option<Held> {
        self.inner().cookies.get(&cookie).cloned()
    }

    /// Take a hold named by the portal request that will end it.
    ///
    /// Returns whether it was taken. The caller must not publish a request
    /// object for a hold that was refused at the ceiling: a request nobody can
    /// see is one nobody can close, and the compositor would keep the screen
    /// awake for it until the owner died.
    fn hold_request(
        &self,
        path: OwnedObjectPath,
        owner: Option<String>,
        app: &str,
        reason: &str,
    ) -> bool {
        let mut inner = self.inner();
        if inner.cookies.len() + inner.requests.len() >= MAX_HOLDS
            || held_by(&inner, owner.as_deref()) >= MAX_HOLDS_PER_OWNER
        {
            tracing::debug!(
                "inhibit: refusing a portal hold from {owner:?}: the ceiling is reached"
            );
            return false;
        }
        inner.requests.insert(path, held(owner, app, reason));
        true
    }

    fn release_request(&self, path: &OwnedObjectPath) -> Option<Held> {
        self.inner().requests.remove(path)
    }

    /// Drop everything a departed bus name was holding.
    ///
    /// Returns the request handles that went with it, because those are
    /// objects on the bus as well as rows in a table and both have to go.
    fn drop_owner(&self, name: &str) -> Vec<OwnedObjectPath> {
        let mut inner = self.inner();
        let owner = Some(name);
        let cookies: Vec<u32> = inner
            .cookies
            .iter()
            .filter(|(_, held)| held.owner.as_deref() == owner)
            .map(|(cookie, _)| *cookie)
            .collect();
        for cookie in &cookies {
            if let Some(held) = inner.cookies.remove(cookie) {
                tracing::info!(
                    "inhibit: {} went away; releasing its hold ({})",
                    held.app,
                    held.reason
                );
            }
        }
        let paths: Vec<OwnedObjectPath> = inner
            .requests
            .iter()
            .filter(|(_, held)| held.owner.as_deref() == owner)
            .map(|(path, _)| path.clone())
            .collect();
        for path in &paths {
            if let Some(held) = inner.requests.remove(path) {
                tracing::info!(
                    "inhibit: {} went away; releasing its request ({})",
                    held.app,
                    held.reason
                );
            }
        }
        paths
    }

    /// Remember the portal connection, so abandoned requests can be removed
    /// from it. Set once the portal object is actually on the bus.
    pub fn set_portal_connection(&self, connection: crate::dbus::sync::Connection) {
        self.inner().portal = Some(connection);
    }

    fn portal_connection(&self) -> Option<crate::dbus::sync::Connection> {
        self.inner().portal.clone()
    }

    /// Record a `SimulateUserActivity` call, returning `true` only when this
    /// caller transitioned the pending bit from false to true and should send
    /// [`Message::Activity`] on the calloop channel.
    fn note_activity(&self) -> bool {
        !self.1.swap(true, Ordering::AcqRel)
    }

    /// Clear the coalescing bit once the compositor has received
    /// [`Message::Activity`], so the next call sends again.
    pub fn clear_activity(&self) {
        self.1.store(false, Ordering::Release);
    }

    /// Coalesced send helper for `SimulateUserActivity`: at most one
    /// [`Message::Activity`] is queued while the compositor has not yet
    /// drained the channel. Clears the bit on send failure so a transient
    /// disconnect or error does not latch it permanently.
    fn send_activity(
        &self,
        sender: &smithay::reexports::calloop::channel::Sender<Message>,
    ) -> bool {
        if !self.note_activity() {
            return false;
        }
        if sender.send(Message::Activity).is_err() {
            self.clear_activity();
            return false;
        }
        true
    }

    #[cfg(test)]
    fn holds(&self) -> usize {
        let inner = self.inner();
        inner.cookies.len() + inner.requests.len()
    }

    #[cfg(test)]
    fn text(&self, cookie: u32) -> Option<(String, String)> {
        self.inner()
            .cookies
            .get(&cookie)
            .map(|held| (held.app.clone(), held.reason.clone()))
    }
}

/// `org.freedesktop.ScreenSaver`, the interface a browser reaches for.
pub struct ScreenSaver {
    registry: Registry,
    sender: smithay::reexports::calloop::channel::Sender<Message>,
}

#[zbus::interface(name = "org.freedesktop.ScreenSaver")]
impl ScreenSaver {
    /// Hold the screensaver off, and answer with the cookie that releases it.
    fn inhibit(
        &self,
        application_name: &str,
        reason_for_inhibit: &str,
        #[zbus(header)] header: zbus::message::Header<'_>,
    ) -> u32 {
        let owner = header.sender().map(|name| name.to_string());
        let cookie = self
            .registry
            .hold(owner, application_name, reason_for_inhibit);
        // The stored, truncated form is what is logged, and only when a hold
        // was actually taken: the raw strings are untrusted bus input, and
        // logging them before the caps let any session peer write
        // multi-megabyte, escape-laden lines into the compositor's journal at
        // INFO — while also being logged as "holding the screen awake" when
        // it had been refused.
        if cookie != 0 {
            if let Some(held) = self.registry.held_for(cookie) {
                tracing::info!(
                    "inhibit: {} is holding the screen awake ({})",
                    held.app,
                    held.reason
                );
            }
        }
        cookie
    }

    /// Give a hold back.
    ///
    /// A cookie nobody holds is not an error the caller can act on — the state
    /// it wanted is the state it has — so this says nothing back and logs.
    fn un_inhibit(&self, cookie: u32, #[zbus(header)] header: zbus::message::Header<'_>) {
        let owner = header.sender().map(|name| name.to_string());
        match self.registry.release(cookie, owner.as_deref()) {
            Some(held) => tracing::info!("inhibit: {} released the screen", held.app),
            None => tracing::debug!("inhibit: nothing holds cookie {cookie}"),
        }
    }

    /// Whether a screensaver is drawing right now.
    ///
    /// Always false, and honestly so. A screensaver is a thing that comes up
    /// on its own and goes away when you touch the mouse, and this compositor
    /// has none of those: locking is either `lock_command`, an
    /// `ext-session-lock` client in a process of its own, or the shell's own
    /// lock screen — and a lock screen is not a screensaver, because touching
    /// the mouse does not end it. Answering the call still matters, because a
    /// client that gets an error on it sometimes concludes the whole interface
    /// is missing and stops inhibiting too.
    fn get_active(&self) -> bool {
        false
    }

    /// How long that screensaver has been up, which for the same reason is
    /// none.
    fn get_active_time(&self) -> u32 {
        0
    }

    /// Somebody is there, even though no input device saw it.
    ///
    /// This is how a program that knows better than the input layer — a
    /// presentation advancing itself, a remote session — pushes both deadlines
    /// back. It goes through the same path a keypress does, so a blanked
    /// screen comes back on.
    fn simulate_user_activity(&self) {
        self.registry.send_activity(&self.sender);
    }
}

/// `org.freedesktop.impl.portal.Inhibit`, for anything speaking to the portal.
///
/// Served on the portal connection beside Settings, ScreenCast, RemoteDesktop
/// and Screenshot — they share a bus name, and a second connection asking for
/// it does not get it.
/// Whether a call came from the portal frontend.
///
/// The other portal interfaces ask the shared frontend registry that their
/// watcher keeps up to date. This object is built with the inhibit registry
/// alone — it is constructed beside the screen-saver service, not beside the
/// portal connection — so it asks the bus which unique name owns the frontend
/// name at the moment of the call. Same question, same answer, and no second
/// watcher whose lifetime would have to be managed for it.
async fn called_by_frontend(
    connection: &zbus::Connection,
    header: &zbus::message::Header<'_>,
) -> bool {
    let sender = header.sender().map(|name| name.as_str());
    // Awaited, not blocked on: this runs inside a method zbus is dispatching,
    // and the connection it would wait for only makes progress on the thread
    // doing the dispatching.
    let owner = match zbus::fdo::DBusProxy::new(connection).await {
        Ok(proxy) => match zbus::names::BusName::try_from(FRONTEND_NAME) {
            Ok(name) => proxy
                .get_name_owner(name)
                .await
                .ok()
                .map(|owner| owner.as_str().to_owned()),
            Err(_) => None,
        },
        Err(_) => None,
    };
    if sender.is_some() && owner.as_deref() == sender {
        return true;
    }
    tracing::warn!("inhibit: refusing a call from {sender:?} — the portal frontend is {owner:?}");
    false
}

pub struct PortalInhibit {
    registry: Registry,
}

impl PortalInhibit {
    pub fn new(registry: Registry) -> Self {
        Self { registry }
    }
}

#[zbus::interface(name = "org.freedesktop.impl.portal.Inhibit")]
impl PortalInhibit {
    /// Version one deliberately.
    ///
    /// Two adds `CreateMonitor` and `QueryEndResponse`, which are about the
    /// session ending — the frontend asking the backend to put a "you are
    /// about to be logged out" dialog on screen and wait for an answer. There
    /// is no logout here to be about: quitting is `exit`, and the compositor
    /// is the session. Claiming the version and then answering those two with
    /// nothing would leave a frontend waiting on a dialog nobody is drawing,
    /// so the version says what is implemented.
    #[zbus(property, name = "version")]
    fn version(&self) -> u32 {
        1
    }

    /// Hold something off for as long as the request object lives.
    ///
    /// The frontend gives the handle the application will close; this exports
    /// a `Request` there, and closing it is what releases the hold. That is
    /// the portal's own lifetime rule and it is a better one than a cookie: an
    /// application that crashes has its request closed by the frontend, and a
    /// frontend that crashes is caught by `watch_owners`.
    ///
    /// A hold that names only flags this compositor cannot honour — logout,
    /// switch-user, suspend — is still taken rather than refused. It costs a
    /// screen that stays lit while an application that asked for something
    /// else is running, and refusing costs an application concluding there is
    /// no inhibit backend at all and giving up on the idle flag with it.
    #[allow(clippy::too_many_arguments)]
    async fn inhibit(
        &self,
        handle: ObjectPath<'_>,
        app_id: &str,
        _window: &str,
        options: HashMap<String, OwnedVariant>,
        #[zbus(object_server)] server: &zbus::ObjectServer,
        #[zbus(signal_emitter)] emitter: zbus::object_server::SignalEmitter<'_>,
        #[zbus(header)] header: zbus::message::Header<'_>,
    ) {
        // The session bus is reachable by every process in the session, and
        // this call is "hold the screen awake". Only the frontend has any
        // business here; a peer that knows the backend's name must not be able
        // to pin the screen by asking directly. Same check as the other
        // `impl.portal` interfaces, against the same name.
        if !called_by_frontend(emitter.connection(), &header).await {
            return;
        }
        let flags = options
            .get("flags")
            .and_then(|value| u32::try_from(value).ok())
            // Absent means the frontend did not pass them on. Idle is the
            // reading that keeps a screen lit that should have been, which is
            // the failure the caller can see; the other way round is a film
            // blanking and no way to tell why.
            .unwrap_or(INHIBIT_IDLE);
        let reason = options
            .get("reason")
            .and_then(|value| <&str>::try_from(value).ok().map(str::to_owned))
            .unwrap_or_default();
        let path = OwnedObjectPath::from(handle);
        let owner = header.sender().map(|name| name.to_string());

        // The hold decides its own fate; what was accepted is what is logged,
        // in the truncated form it was stored in. The strings are the
        // frontend's passthrough of an application's own words — unbounded
        // bus input, logged raw at INFO before the caps — and a refused hold
        // is not one "holding the screen awake".
        let taken = self
            .registry
            .hold_request(path.clone(), owner.clone(), app_id, &reason);
        if taken {
            if flags & INHIBIT_IDLE == 0 {
                // Held anyway — see the comment on `hold_request` — but said
                // honestly, at debug: a screen that stays lit for a hold
                // naming logout is the caller's information to have.
                tracing::debug!(
                    "inhibit: {} asked for flags {flags}; only idle is honoured here",
                    self.registry
                        .inner()
                        .requests
                        .get(&path)
                        .map(|held| held.app.clone())
                        .unwrap_or_default()
                );
            } else {
                let held = self.registry.inner().requests.get(&path).cloned();
                if let Some(held) = held {
                    tracing::info!(
                        "inhibit: {} is holding the screen awake ({})",
                        held.app,
                        held.reason
                    );
                }
            }
        } else {
            tracing::debug!(
                "inhibit: refusing a portal hold from {owner:?}: the ceiling is reached"
            );
        }
        if !taken {
            return;
        }
        let request = RequestObject {
            path: path.clone(),
            registry: self.registry.clone(),
            owner,
        };
        if let Err(e) = server.at(&path, request).await {
            // The hold stands, but nothing can end it by hand — so end it
            // here rather than leaving a screen lit for the session.
            tracing::warn!("inhibit: could not publish request {path}: {e}");
            self.registry.release_request(&path);
        }
    }
}

/// The request object the frontend closes when the application is done.
struct RequestObject {
    path: OwnedObjectPath,
    registry: Registry,
    /// The unique bus name that created this request, which is the frontend
    /// the hold was taken through. The session bus is reachable by every
    /// process in the session, and a peer that knows the path must not be able
    /// to release a screen hold it did not take.
    owner: Option<String>,
}

#[zbus::interface(name = "org.freedesktop.impl.portal.Request")]
impl RequestObject {
    async fn close(
        &self,
        #[zbus(header)] header: zbus::message::Header<'_>,
        #[zbus(object_server)] server: &zbus::ObjectServer,
    ) {
        let caller = header.sender().map(|name| name.to_string());
        if self.owner != caller {
            tracing::warn!(
                "inhibit: refusing Close from {caller:?} for request {}, which belongs to {:?}",
                self.path,
                self.owner
            );
            return;
        }
        match self.registry.release_request(&self.path) {
            Some(held) => tracing::info!("inhibit: {} released the screen", held.app),
            None => tracing::debug!("inhibit: request {} was already closed", self.path),
        }
        // And off the bus, or a desktop accumulates one dead request object
        // per video watched.
        if let Err(e) = server.remove::<RequestObject, _>(&self.path).await {
            tracing::warn!(
                "inhibit: could not take request {} off the bus: {e}",
                self.path
            );
        }
    }
}

/// How long any single call on the ScreenSaver connection may run.
///
/// zbus's default is no bound at all, so a bus daemon that stopped answering
/// left calling threads waiting forever. Matches `notification.rs`.
const CALL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);

/// How long startup waits for the bus before giving up on the ScreenSaver
/// interface. Matches `notification.rs`.
const START_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// Claim `org.freedesktop.ScreenSaver` and start answering.
///
/// A failure is not fatal, on the same terms as every other bus service here:
/// a session with no D-Bus, or one where a real screensaver daemon already
/// holds the name, still has a working compositor. It simply has the idle
/// policy it had a moment ago.
pub fn start(
    registry: Registry,
    sender: smithay::reexports::calloop::channel::Sender<Message>,
    session_compositor: bool,
) -> anyhow::Result<crate::dbus::sync::Connection> {
    let server_registry = registry.clone();
    let built = crate::dbus_util::with_deadline(
        START_TIMEOUT,
        "inhibit-bus",
        move || -> anyhow::Result<crate::dbus::sync::Connection> {
            let mut builder =
                crate::dbus::sync::connection::Builder::session().method_timeout(CALL_TIMEOUT);
            for path in SCREENSAVER_PATHS {
                builder = builder.serve_at(
                    path,
                    ScreenSaver {
                        registry: server_registry.clone(),
                        sender: sender.clone(),
                    },
                );
            }
            let connection = builder.build_blocking()?;

            // With `crate::dbus::name_flags`, like every other name here: queued for
            // rather than taken, so a screensaver daemon somebody started on purpose
            // wins and this gets the name back when that daemon exits.
            // Asked for at all only by the session's own compositor — see
            // `crate::dbus::may_claim`, the rule this obeys like every other name.
            if crate::dbus::may_claim(session_compositor) {
                let reply = connection.take_name(SCREENSAVER_NAME, crate::dbus::name_flags());
                crate::dbus::log_name_reply(SCREENSAVER_NAME, reply);
            } else {
                crate::dbus::log_name_skipped(SCREENSAVER_NAME);
            }

            Ok(connection)
        },
    );
    let connection = match built {
        Deadline::Answered(Ok(connection)) => connection,
        Deadline::Answered(Err(e)) => return Err(e),
        Deadline::Expired => {
            return Err(anyhow::anyhow!(
                "the session bus did not answer within {START_TIMEOUT:?}"
            ));
        }
        Deadline::Unspawned(error) => {
            return Err(anyhow::anyhow!(
                "the session bus could not be asked: no deadline thread: {error}"
            ));
        }
    };

    watch_owners(connection.clone(), registry);
    Ok(connection)
}

/// Drop every hold a departed connection was holding.
///
/// The thread that makes an inhibit safe to grant. Without it the rule would
/// have to be a timeout — "no application holds the screen awake for more than
/// an hour" — which is wrong in both directions: it cuts off a long film and
/// it still leaves an hour of lit screen after a crash.
fn watch_owners(connection: crate::dbus::sync::Connection, registry: Registry) {
    std::thread::Builder::new()
        .name("viewport-inhibit-watch".to_owned())
        .spawn(move || {
            let proxy = match crate::dbus::sync::bus_proxy(&connection) {
                Ok(proxy) => proxy,
                Err(e) => {
                    tracing::warn!("inhibit: could not watch for departures: {e}");
                    return;
                }
            };
            let changes = match crate::dbus::sync::block_on(proxy.receive_name_owner_changed()) {
                Ok(changes) => changes,
                Err(e) => {
                    tracing::warn!("inhibit: could not watch for departures: {e}");
                    return;
                }
            };
            let mut changes = changes;

            while let Some(change) = crate::dbus::sync::next_signal(&mut changes) {
                let Ok(args) = change.args() else { continue };
                // A name that moved to a new owner is a service restarting,
                // not a client that went away.
                if args.new_owner().is_some() {
                    continue;
                }
                let gone = args.name().to_string();
                let abandoned = registry.drop_owner(&gone);
                if abandoned.is_empty() && !gone.starts_with(':') {
                    // Well-known names come and go all session; only unique
                    // names hold anything here.
                    continue;
                }
                if let Some(portal) = registry.portal_connection() {
                    for path in &abandoned {
                        if let Err(e) = portal
                            .object_server()
                            .remove_blocking::<RequestObject>(path.clone())
                        {
                            tracing::warn!("inhibit: could not take {path} off the bus: {e}");
                        }
                    }
                }
            }
        })
        .map(|_| ())
        .unwrap_or_else(|e| tracing::warn!("inhibit: could not start the watcher: {e}"));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn registry() -> Registry {
        Registry::default()
    }

    /// A portal request path with the given leaf.
    fn path(leaf: &str) -> OwnedObjectPath {
        OwnedObjectPath::try_from(format!("/org/freedesktop/portal/desktop/request{leaf}"))
            .expect("a valid path")
    }

    #[test]
    fn nothing_is_held_to_begin_with() {
        assert!(!registry().inhibited());
    }

    #[test]
    fn a_hold_keeps_the_screen_awake_until_it_is_given_back() {
        let registry = registry();
        let cookie = registry.hold(Some(":1.7".to_owned()), "firefox", "playing video");
        assert!(registry.inhibited());
        assert!(registry.release(cookie, Some(":1.7")).is_some());
        assert!(!registry.inhibited());
    }

    #[test]
    fn cookies_are_never_zero() {
        // Zero is what a client that never got one has, so it can never be a
        // cookie: a zero handed back is this compositor's fault rather than an
        // ambiguity the client has to resolve.
        let registry = registry();
        for _ in 0..4 {
            assert_ne!(registry.hold(None, "app", ""), 0);
        }
    }

    #[test]
    fn one_program_cannot_release_anothers_hold() {
        // A cookie is a small integer on a bus every process in the session
        // can reach. Guessing one must not turn somebody else's screen off.
        let registry = registry();
        let cookie = registry.hold(Some(":1.7".to_owned()), "mpv", "playing video");
        assert!(registry.release(cookie, Some(":1.9")).is_none());
        assert!(registry.inhibited(), "the hold stands");
        assert!(registry.release(cookie, Some(":1.7")).is_some());
    }

    #[test]
    fn releasing_a_cookie_nobody_holds_is_not_a_crash() {
        let registry = registry();
        assert!(registry.release(17, Some(":1.7")).is_none());
        assert!(!registry.inhibited());
    }

    #[test]
    fn a_hold_dies_with_the_connection_that_took_it() {
        // The case this exists for: a player killed mid-film never calls
        // UnInhibit, and nothing else would ever release it.
        let registry = registry();
        registry.hold(Some(":1.7".to_owned()), "mpv", "playing video");
        registry.hold(Some(":1.9".to_owned()), "firefox", "playing video");
        assert_eq!(
            registry.drop_owner(":1.7").len(),
            0,
            "no requests, only a cookie"
        );
        assert!(registry.inhibited(), "firefox is still watching something");
        registry.drop_owner(":1.9");
        assert!(!registry.inhibited());
    }

    #[test]
    fn a_portal_request_is_held_until_it_is_closed() {
        let registry = registry();
        let path = OwnedObjectPath::try_from("/org/freedesktop/portal/desktop/request/1_7/t")
            .expect("a valid path");
        registry.hold_request(
            path.clone(),
            Some(":1.7".to_owned()),
            "org.gnome.Totem",
            "video",
        );
        assert!(registry.inhibited());
        assert!(registry.release_request(&path).is_some());
        assert!(!registry.inhibited());
    }

    #[test]
    fn a_dead_frontend_takes_its_requests_with_it() {
        // A frontend that crashed calls Close on nothing, and the request
        // objects it left behind have to come off the bus as well as out of
        // the table — which is why this returns the paths.
        let registry = registry();
        let path = OwnedObjectPath::try_from("/org/freedesktop/portal/desktop/request/1_7/t")
            .expect("a valid path");
        registry.hold_request(
            path.clone(),
            Some(":1.7".to_owned()),
            "org.gnome.Totem",
            "video",
        );
        assert_eq!(registry.drop_owner(":1.7"), vec![path]);
        assert!(!registry.inhibited());
    }

    /// `Inhibit` is a method any session peer can call in a loop. One owner
    /// must not be able to hold the table for itself; a different owner is
    /// still served, because that is an honest client on the same bus.
    #[test]
    fn holds_are_capped_per_owner() {
        let registry = registry();
        for _ in 0..MAX_HOLDS_PER_OWNER {
            assert_ne!(registry.hold(Some(":1.7".to_owned()), "app", "reason"), 0);
        }
        assert_eq!(
            registry.hold(Some(":1.7".to_owned()), "app", "reason"),
            0,
            "the owner's ceiling must refuse rather than grow"
        );
        assert_ne!(registry.hold(Some(":1.9".to_owned()), "app", "reason"), 0);
        assert_eq!(registry.holds(), MAX_HOLDS_PER_OWNER + 1);
    }

    /// The other half of the ceiling: many owners, each under their own limit,
    /// still cannot grow the table without bound.
    #[test]
    fn holds_are_capped_in_total() {
        let registry = registry();
        for owner in 0..MAX_HOLDS / MAX_HOLDS_PER_OWNER {
            for _ in 0..MAX_HOLDS_PER_OWNER {
                assert_ne!(
                    registry.hold(Some(format!(":1.{owner}")), "app", "reason"),
                    0
                );
            }
        }
        assert_eq!(registry.holds(), MAX_HOLDS);
        assert_eq!(registry.hold(Some(":1.999".to_owned()), "app", "reason"), 0);
        assert_eq!(
            registry.holds(),
            MAX_HOLDS,
            "the refused hold was not stored"
        );
    }

    /// A portal hold that was refused must not publish a request object: one
    /// nobody can see is one nobody can close, and the screen would stay lit
    /// for it until the owner died.
    #[test]
    fn a_portal_hold_is_refused_at_the_ceiling() {
        let registry = registry();
        for n in 0..MAX_HOLDS_PER_OWNER {
            let path = OwnedObjectPath::try_from(format!("/request/{n}")).expect("a path");
            assert!(registry.hold_request(path, Some(":1.7".to_owned()), "app", "reason"));
        }
        let path = OwnedObjectPath::try_from("/request/last").expect("a path");
        assert!(
            !registry.hold_request(path.clone(), Some(":1.7".to_owned()), "app", "reason"),
            "the ceiling has to refuse the request"
        );
        assert!(registry.release_request(&path).is_none());
        assert_eq!(registry.holds(), MAX_HOLDS_PER_OWNER);
    }

    /// The application name and reason are strings from a bus client; they are
    /// bounded before they are stored, not when they are logged.
    #[test]
    fn hold_text_is_truncated_at_ingestion() {
        let registry = registry();
        let cookie = registry.hold(
            Some(":1.7".to_owned()),
            &"a".repeat(MAX_APP * 2),
            &"r".repeat(MAX_REASON * 2),
        );
        let (app, reason) = registry.text(cookie).expect("the hold was taken");
        assert_eq!(app.len(), MAX_APP);
        assert_eq!(reason.len(), MAX_REASON);
    }

    /// `inhibited()` is read on the compositor's idle path. A panic in a bus
    /// handler must leave a readable table, not a panic in the frame loop.
    #[test]
    fn a_poisoned_table_does_not_take_the_idle_path_down() {
        let registry = registry();
        {
            let registry = registry.clone();
            let _ = std::thread::spawn(move || {
                let _guard = registry.0.lock().unwrap();
                panic!("poison the table");
            })
            .join();
        }
        assert!(!registry.inhibited());
    }

    #[test]
    fn the_two_interfaces_share_one_answer() {
        // Held by a cookie and by a request at once — a browser inhibiting
        // directly while a sandboxed player goes through the portal — and idle
        // stays off until both are gone.
        let registry = registry();
        let cookie = registry.hold(Some(":1.7".to_owned()), "firefox", "playing video");
        let path = OwnedObjectPath::try_from("/org/freedesktop/portal/desktop/request/1_9/t")
            .expect("a valid path");
        registry.hold_request(
            path.clone(),
            Some(":1.9".to_owned()),
            "org.gnome.Totem",
            "video",
        );
        assert_eq!(registry.holds(), 2);

        registry.release(cookie, Some(":1.7"));
        assert!(registry.inhibited(), "the portal hold is still there");
        registry.release_request(&path);
        assert!(!registry.inhibited());
    }

    /// A refused hold does not spend a cookie.
    ///
    /// The counter was advanced before the ceiling was checked, so a client
    /// hammering a full table pushed `next` round the whole `u32` space and
    /// landed it back on a cookie somebody has been holding for months —
    /// which `cookies.insert` then overwrote, and the old holder's release
    /// released the newcomer's hold instead.
    #[test]
    fn a_refused_hold_does_not_advance_the_cookie_counter() {
        let registry = registry();
        let first = registry.hold(None, "a", "");
        for _ in 0..MAX_HOLDS {
            registry.hold(None, "filler", "");
        }
        // The table is full now. Refused holds do not spend counters.
        assert_eq!(registry.hold(None, "refused", ""), 0);
        assert_eq!(registry.hold(None, "refused again", ""), 0);
        // And releasing the first still works: nothing overwrote it.
        assert!(registry.release(first, None).is_some());
    }

    /// The counter wraps past occupied cookies rather than onto them.
    ///
    /// A cookie that lives for the session (a browser's, holding the screen
    /// awake) sits in the table while `next` counts through the rest of the
    /// space; when it arrives back at the occupied value, the insert used to
    /// take the row. Driven by seeding the counter rather than by spinning
    /// four billion holds through the mutex.
    #[test]
    fn a_wrapped_counter_skips_live_cookies() {
        let registry = registry();
        // The live hold: cookie 1, held for the session. The counter sits at
        // one after it, as it would after a full trip round the space.
        let live = registry.hold(None, "live", "");
        assert_eq!(live, 1);
        {
            let mut inner = registry.inner();
            inner.next = u32::MAX;
        }
        // The next hold wraps onto one — the value the live hold owns. It
        // must skip past instead of taking the row.
        let other = registry.hold(None, "other", "");
        assert_ne!(
            other, live,
            "the wrapped counter took the live cookie's row"
        );
        // Both holds are live in the table: the newcomer did not replace it.
        assert_eq!(registry.holds(), 2);
        assert!(
            registry.release(live, None).is_some(),
            "the live hold survived"
        );
    }

    /// Every hold is named by a value no other hold in the session has.
    ///
    /// The cookie is the handle an application remembers for hours, and
    /// `UnInhibit` is a bare integer on a bus every process can reach. Two
    /// live holds sharing one would mean one client's release ends the
    /// other's — the second's `UnInhibit` then finds nothing while its screen
    /// darkens under the film.
    #[test]
    fn cookies_are_unique() {
        let registry = registry();
        let mut seen = std::collections::HashSet::new();
        // Spread across owners: the per-owner ceiling is not what this is
        // measuring, and hitting it would look like a uniqueness failure.
        for n in 0..MAX_HOLDS_PER_OWNER * 2 {
            let cookie = registry.hold(Some(format!(":1.{n}")), "app", "reason");
            assert_ne!(cookie, 0, "hold {n} was refused");
            assert!(seen.insert(cookie), "cookie {cookie} was handed out twice");
        }
        assert_eq!(seen.len(), MAX_HOLDS_PER_OWNER * 2);
        assert_eq!(registry.holds(), seen.len(), "one row per cookie");
    }

    /// A cookie that was given back is not handed to the next caller.
    ///
    /// "Never reused within a session" is the rule the counter exists for: a
    /// client that released and a client that then asked would otherwise name
    /// the same row, and a stale `UnInhibit` arriving from the first would end
    /// the second one's hold — or be indistinguishable from a double release.
    #[test]
    fn a_released_cookie_is_not_handed_out_again() {
        let registry = registry();
        let first = registry.hold(Some(":1.7".to_owned()), "mpv", "playing video");
        assert!(registry.release(first, Some(":1.7")).is_some());
        let second = registry.hold(Some(":1.9".to_owned()), "firefox", "playing video");
        assert_ne!(first, second, "the released cookie came back round");
        assert!(
            registry.release(first, Some(":1.9")).is_none(),
            "the stale cookie named nothing"
        );
        assert!(
            registry.inhibited(),
            "and the new hold still decides the answer"
        );
    }

    /// Releasing the same cookie twice is answered, not failed.
    ///
    /// Clients call `UnInhibit` on their way out and again from some cleanup
    /// path, and a cookie nobody holds is the state the caller wanted. What
    /// must not happen is the second call taking a decision on someone else's
    /// behalf: it must drop no row and so change no suspend decision.
    #[test]
    fn releasing_the_same_cookie_twice_is_a_no_op() {
        let registry = registry();
        let cookie = registry.hold(Some(":1.7".to_owned()), "mpv", "playing video");
        let other = registry.hold(Some(":1.9".to_owned()), "firefox", "playing video");
        assert!(registry.release(cookie, Some(":1.7")).is_some());
        let after_first = registry.holds();
        assert!(registry.inhibited(), "the other hold is still standing");
        assert!(registry.release(cookie, Some(":1.7")).is_none());
        assert!(registry.release(cookie, Some(":1.7")).is_none());
        assert_eq!(
            registry.holds(),
            after_first,
            "a stale release took a row with it"
        );
        assert_eq!(registry.holds(), 1);
        assert!(
            registry.inhibited(),
            "the remaining hold still decides the answer"
        );
        assert!(registry.release(other, Some(":1.9")).is_some());
        assert!(!registry.inhibited());
    }

    /// Closing the same portal request twice is likewise a no-op: the frontend
    /// closes on teardown and again when the object goes, and the second close
    /// must not take another request's row.
    #[test]
    fn closing_a_request_twice_is_a_no_op() {
        let registry = registry();
        let a = path("/1_7/a");
        let b = path("/1_7/b");
        assert!(registry.hold_request(
            a.clone(),
            Some(":1.7".to_owned()),
            "org.gnome.Totem",
            "video"
        ));
        assert!(registry.hold_request(
            b.clone(),
            Some(":1.7".to_owned()),
            "org.gnome.Totem",
            "video"
        ));
        assert!(registry.release_request(&a).is_some());
        assert!(registry.release_request(&a).is_none());
        assert_eq!(registry.holds(), 1, "the second close left b alone");
        assert!(registry.inhibited());
        assert!(registry.release_request(&b).is_some());
        assert!(!registry.inhibited());
    }

    /// A client that dies loses every hold it had, and nothing else.
    ///
    /// One client holds more than one thing — two films, a call, a download —
    /// and a player killed mid-film never calls `UnInhibit` for any of them.
    /// The drop is by owner, so it has to sweep all of its cookies and all of
    /// its request objects while leaving another client's holds standing.
    #[test]
    fn a_dead_client_loses_every_hold_it_had() {
        let registry = registry();
        let mine: Vec<u32> = (0..4)
            .map(|_| registry.hold(Some(":1.7".to_owned()), "chromium", "playing video"))
            .collect();
        let request = path("/1_7/call");
        assert!(registry.hold_request(
            request.clone(),
            Some(":1.7".to_owned()),
            "chromium",
            "call"
        ));
        let theirs = registry.hold(Some(":1.9".to_owned()), "firefox", "playing video");

        assert_eq!(registry.drop_owner(":1.7"), vec![request.clone()]);
        for cookie in &mine {
            assert!(
                registry.held_for(*cookie).is_none(),
                "cookie {cookie} outlived its owner"
            );
            assert!(
                registry.release(*cookie, Some(":1.7")).is_none(),
                "cookie {cookie} is still releasable"
            );
        }
        assert!(registry.release_request(&request).is_none());
        assert_eq!(registry.holds(), 1, "only the other client's hold is left");
        assert!(
            registry.inhibited(),
            "the other client is still watching something"
        );
        assert!(registry.release(theirs, Some(":1.9")).is_some());
        assert!(!registry.inhibited());
    }

    /// Either interface alone is enough to keep the session up.
    ///
    /// `refresh_idle_inhibit` asks the registry one question and reads the
    /// answer off that one table. A hold taken by a browser over
    /// `org.freedesktop.ScreenSaver` and one taken through
    /// `org.freedesktop.impl.portal.Inhibit` are the same kind of row to the
    /// idle path, so each alone answers yes — and the ceiling counts them
    /// together, because they are one table.
    #[test]
    fn either_interface_alone_holds_the_screen() {
        let cookie_only = registry();
        let cookie = cookie_only.hold(Some(":1.7".to_owned()), "firefox", "playing video");
        assert_ne!(cookie, 0);
        assert!(cookie_only.inhibited());
        assert_eq!(cookie_only.holds(), 1);

        let portal_only = registry();
        assert!(portal_only.hold_request(
            path("/1_9/t"),
            Some(":1.9".to_owned()),
            "org.gnome.Totem",
            "video"
        ));
        assert!(portal_only.inhibited());
        assert_eq!(portal_only.holds(), 1);
    }

    /// The per-owner ceiling is one ceiling, not one per interface: a session
    /// peer cannot double its allowance by alternating between them.
    #[test]
    fn the_per_owner_ceiling_counts_both_interfaces() {
        let registry = registry();
        for _ in 0..MAX_HOLDS_PER_OWNER - 1 {
            assert_ne!(registry.hold(Some(":1.7".to_owned()), "app", "reason"), 0);
        }
        let last = path("/1_7/last");
        assert!(
            registry.hold_request(last, Some(":1.7".to_owned()), "app", "reason"),
            "the sixteenth hold fits"
        );
        assert!(
            !registry.hold_request(
                path("/1_7/blocked"),
                Some(":1.7".to_owned()),
                "app",
                "reason"
            ),
            "the ceiling is shared between the interfaces"
        );
        assert_eq!(
            registry.hold(Some(":1.7".to_owned()), "app", "reason"),
            0,
            "and so is the refusal"
        );
        assert_eq!(registry.holds(), MAX_HOLDS_PER_OWNER);
        assert!(registry.inhibited(), "the holds already taken still stand");
    }

    /// A burst of `SimulateUserActivity` calls queues a single message until
    /// the compositor drains it and clears the pending bit; a send failure
    /// clears the bit so it cannot latch permanently.
    #[test]
    fn simulate_user_activity_coalesces_until_cleared() {
        let registry = registry();
        let (sender, receiver) = smithay::reexports::calloop::channel::channel();

        assert!(registry.send_activity(&sender));
        assert!(!registry.send_activity(&sender));
        assert!(!registry.send_activity(&sender));
        assert!(matches!(receiver.try_recv(), Ok(Message::Activity)));
        assert!(receiver.try_recv().is_err(), "burst must coalesce to one");

        // Still latched until the compositor clears it.
        assert!(!registry.send_activity(&sender));
        assert!(receiver.try_recv().is_err());

        registry.clear_activity();
        assert!(registry.send_activity(&sender));
        assert!(matches!(receiver.try_recv(), Ok(Message::Activity)));

        // A failed send must not leave the bit stuck true.
        registry.clear_activity();
        drop(receiver);
        assert!(!registry.send_activity(&sender));
        let (sender2, receiver2) = smithay::reexports::calloop::channel::channel();
        assert!(registry.send_activity(&sender2));
        assert!(matches!(receiver2.try_recv(), Ok(Message::Activity)));
    }
}
