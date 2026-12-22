// SPDX-License-Identifier: GPL-3.0-or-later
//
// org.freedesktop.impl.portal.InputCapture and its receiver-side EI transport.

use crate::dbus::sync::EmitSignalExt as _;
use std::{
    collections::{HashMap, HashSet},
    io,
    os::fd::OwnedFd,
    sync::{Arc, Mutex},
};

use reis::{
    calloop::{EisRequestSource, EisRequestSourceEvent},
    eis,
    enumflags2::BitFlags,
    request::{Device, DeviceCapability, EisRequest},
};
use smithay::{
    backend::input::{
        Axis, AxisSource, ButtonState, Event, InputBackend, InputEvent, KeyState, KeyboardKeyEvent,
        PointerAxisEvent, PointerButtonEvent, PointerMotionEvent,
    },
    input::keyboard::{FilterResult, KeymapFile, ModifiersState, SerializedMods},
    reexports::calloop::{PostAction, RegistrationToken},
    utils::{Logical, Point, SERIAL_COUNTER},
};
use zbus::{ObjectPath, OwnedObjectPath, OwnedVariant};

use crate::screencast::portal::{Message, SessionObject, Sessions};

pub const KEYBOARD: u32 = 1;
pub const POINTER: u32 = 2;
pub const SUPPORTED_CAPABILITIES: u32 = KEYBOARD | POINTER;

const OBJECT_PATH: &str = "/org/freedesktop/portal/desktop";
const INTERFACE: &str = "org.freedesktop.impl.portal.InputCapture";
const RESPONSE_SUCCESS: u32 = 0;
const RESPONSE_CANCELLED: u32 = 1;
const RESPONSE_FAILED: u32 = 2;

/// The most barriers one `SetPointerBarriers` may install.
///
/// Every accepted barrier is tested against every pointer motion of every
/// enabled session — `crosses`, per barrier, on the compositor thread — and
/// admitting one costs `valid_barrier`'s scan of the zone list twice over.
/// The list was uncapped, so a granted session (any app the user once
/// approved at the picker) could install tens of thousands of barriers and
/// burn a core per motion. The protocol has a channel for what does not make
/// it — `failed_barriers` — and 64 is the ceiling `crate::shortcuts` already
/// puts on one picker's request.
const MAX_BARRIERS_PER_REQUEST: usize = 64;

/// How many portal sessions may exist at once.
///
/// One table is shared by every portal interface — screen shares, remote
/// desktops and input captures — and this ceiling matches
/// `crate::screencast::portal::MAX_SESSIONS` (and `REMEMBERED_LIMIT`). A
/// frontend that never closes a session leaves its row and its bus object
/// behind for the session's lifetime; a fresh handle past the ceiling is
/// refused, while replacing a handle already in the table does not grow it
/// and still fits.
const MAX_SESSIONS: usize = 32;

/// Insert one row in the shared portal session table if it has room.
///
/// Mirrors `Frontend::insert_session` in `crate::screencast::portal` (private
/// to that module): a fresh handle past [`MAX_SESSIONS`] is refused and
/// leaves the table unchanged, while replacing an existing handle does not
/// grow the table. `Some(displaced)` is the row the insert replaced, exactly
/// as `HashMap::insert` returns it.
fn insert_portal_session(
    frontend: &mut crate::screencast::portal::Frontend,
    path: OwnedObjectPath,
    session: crate::screencast::portal::Session,
) -> Option<Option<crate::screencast::portal::Session>> {
    if !frontend.sessions.contains_key(&path) && frontend.sessions.len() >= MAX_SESSIONS {
        return None;
    }
    Some(frontend.sessions.insert(path, session))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Zone {
    pub width: u32,
    pub height: u32,
    pub x: i32,
    pub y: i32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Barrier {
    pub id: u32,
    pub x1: i32,
    pub y1: i32,
    pub x2: i32,
    pub y2: i32,
}

#[derive(Debug)]
struct Session {
    generation: u64,
    app_id: String,
    started: bool,
    capabilities: u32,
    enabled: bool,
    eis: bool,
    barriers: Vec<Barrier>,
}

#[derive(Debug)]
struct State {
    sessions: HashMap<OwnedObjectPath, Session>,
    zones: Vec<Zone>,
    zone_set: u32,
    next_generation: u64,
}

impl Default for State {
    fn default() -> Self {
        Self {
            sessions: HashMap::new(),
            zones: Vec::new(),
            zone_set: 1,
            next_generation: 0,
        }
    }
}

#[derive(Clone, Default)]
pub struct Shared(Arc<Mutex<State>>);

impl Shared {
    pub fn update_zones(&self, zones: Vec<Zone>) -> Vec<OwnedObjectPath> {
        let mut state = crate::dbus_util::lock_unpoisoned(&self.0);
        if state.zones == zones {
            return Vec::new();
        }
        state.zones = zones;
        state.zone_set = state.zone_set.wrapping_add(1).max(1);
        for session in state.sessions.values_mut() {
            session.barriers.clear();
        }
        state.sessions.keys().cloned().collect()
    }

    fn remove(&self, path: &OwnedObjectPath, generation: u64) {
        let mut state = crate::dbus_util::lock_unpoisoned(&self.0);
        if state
            .sessions
            .get(path)
            .is_some_and(|session| session_generation_matches(session, generation))
        {
            state.sessions.remove(path);
        }
    }
}

#[derive(Clone, Default)]
pub struct Signals(crate::dbus_util::BusSignals);

impl Signals {
    pub fn set_connection(&self, connection: crate::dbus::sync::Connection) {
        self.0.set_connection(connection);
    }

    fn emit(
        &self,
        member: &str,
        session: &OwnedObjectPath,
        options: HashMap<String, OwnedVariant>,
    ) {
        let Some(connection) = self.0.connection() else {
            return;
        };
        if let Err(error) = connection.emit_blocking(
            None::<&str>,
            OBJECT_PATH,
            INTERFACE,
            member,
            &(session.as_ref(), options),
        ) {
            tracing::warn!("input capture: could not emit {member}: {error}");
        }
    }

    pub fn disabled(&self, session: &OwnedObjectPath) {
        self.emit("Disabled", session, HashMap::new());
    }

    pub fn zones_changed(&self, session: &OwnedObjectPath) {
        self.emit("ZonesChanged", session, HashMap::new());
    }

    fn activated(
        &self,
        session: &OwnedObjectPath,
        activation_id: u32,
        cursor: Point<f64, Logical>,
        barrier_id: u32,
    ) {
        let mut options = HashMap::new();
        options.insert("activation_id".into(), OwnedVariant::from(activation_id));
        options.insert(
            "cursor_position".into(),
            crate::dbus_util::owned((cursor.x, cursor.y)),
        );
        options.insert("barrier_id".into(), OwnedVariant::from(barrier_id));
        self.emit("Activated", session, options);
    }

    fn deactivated(
        &self,
        session: &OwnedObjectPath,
        activation_id: u32,
        cursor: Point<f64, Logical>,
    ) {
        let mut options = HashMap::new();
        options.insert("activation_id".into(), OwnedVariant::from(activation_id));
        options.insert(
            "cursor_position".into(),
            crate::dbus_util::owned((cursor.x, cursor.y)),
        );
        self.emit("Deactivated", session, options);
    }
}

pub struct InputCapture {
    sender: smithay::reexports::calloop::channel::Sender<Message>,
    sessions: Sessions,
    shared: Shared,
}

impl InputCapture {
    pub fn new(
        sender: smithay::reexports::calloop::channel::Sender<Message>,
        sessions: Sessions,
        shared: Shared,
    ) -> Self {
        Self {
            sender,
            sessions,
            shared,
        }
    }

    fn authenticated(&self, header: &zbus::message::Header<'_>) -> bool {
        crate::screencast::portal::called_by_frontend(&self.sessions, "input capture", header)
    }

    fn valid_session(&self, path: &OwnedObjectPath, app_id: &str) -> Result<(), zbus::fdo::Error> {
        let state = crate::dbus_util::lock_unpoisoned(&self.shared.0);
        match state.sessions.get(path) {
            Some(session) if session.app_id == app_id => Ok(()),
            Some(_) => Err(zbus::fdo::Error::AccessDenied(
                "session belongs to another application".into(),
            )),
            None => Err(zbus::fdo::Error::InvalidArgs(format!(
                "unknown session {path}"
            ))),
        }
    }

    async fn create(
        &self,
        path: OwnedObjectPath,
        app_id: &str,
        server: &zbus::ObjectServer,
        owner: Option<String>,
    ) -> Result<u64, String> {
        let generation = {
            let mut state = crate::dbus_util::lock_unpoisoned(&self.shared.0);
            state.next_generation = state.next_generation.wrapping_add(1).max(1);
            state.next_generation
        };
        // The shared portal table has a ceiling, the same one ScreenCast and
        // RemoteDesktop are held to: a fresh handle past it is refused before
        // either table is touched, while replacing an existing handle fits.
        let displaced = {
            let mut sessions = crate::dbus_util::lock_unpoisoned(&self.sessions);
            match insert_portal_session(
                &mut sessions,
                path.clone(),
                crate::screencast::portal::Session::new_input_capture(app_id, owner, generation),
            ) {
                Some(displaced) => displaced,
                None => {
                    tracing::warn!(
                        "input capture: refusing session {path} — {} sessions already exist, \
                         which is the ceiling",
                        sessions.sessions.len()
                    );
                    return Err("too many portal sessions".to_owned());
                }
            }
        };
        let mut revoked = None;
        if let Some(displaced) = displaced {
            if displaced.input_capture {
                revoked = Some(displaced.input_capture_generation);
            }
            crate::screencast::portal::release_session(&displaced, &path, &self.sender);
            if let Err(error) = server.remove::<SessionObject, _>(&path).await {
                tracing::warn!(
                    "input capture: could not take a replaced session off the bus: {error}"
                );
            }
        }
        let displaced_state = crate::dbus_util::lock_unpoisoned(&self.shared.0)
            .sessions
            .insert(
                path.clone(),
                Session {
                    generation,
                    app_id: app_id.to_owned(),
                    started: false,
                    capabilities: 0,
                    enabled: false,
                    eis: false,
                    barriers: Vec::new(),
                },
            );
        if let Some(displaced) = displaced_state {
            // The state row is overwritten rather than forgotten: an earlier
            // session at the same path may still have a live EI connection,
            // and the compositor only disables/deactivates one whose
            // generation matches. `release_session` already sent this for
            // the portal row, so only send the extra revocation when the
            // overwritten state row's generation is a different one.
            if revoked != Some(displaced.generation) {
                let _ = self.sender.send(Message::RevokeInputCapture {
                    session: path.clone(),
                    generation: displaced.generation,
                });
            }
        }
        if let Err(error) = server
            .at(
                &path,
                SessionObject {
                    path: path.clone(),
                    sender: self.sender.clone(),
                    sessions: self.sessions.clone(),
                },
            )
            .await
        {
            self.forget_rows(&path, generation);
            return Err(error.to_string());
        }
        Ok(generation)
    }

    /// Drop the rows belonging to one session generation from both tables.
    ///
    /// Returns whether either table held a row for this generation, so the
    /// caller knows whether the bus object it published is still its own to
    /// remove. The generation check is what keeps a late cleanup from
    /// deleting a newer session created at the same path in the meantime.
    fn forget_rows(&self, path: &OwnedObjectPath, generation: u64) -> bool {
        let state_removed = {
            let mut state = crate::dbus_util::lock_unpoisoned(&self.shared.0);
            if state
                .sessions
                .get(path)
                .is_some_and(|session| session.generation == generation)
            {
                state.sessions.remove(path);
                true
            } else {
                false
            }
        };
        let portal_removed = {
            let mut sessions = crate::dbus_util::lock_unpoisoned(&self.sessions);
            let matches = sessions.sessions.get(path).is_some_and(|session| {
                session.input_capture && session.input_capture_generation == generation
            });
            if matches {
                sessions.sessions.remove(path);
            }
            matches
        };
        state_removed || portal_removed
    }

    /// Take a session that never started back off both tables and the bus.
    ///
    /// `CreateSession` creates the row and answers with `Start` in one call;
    /// a refused or cancelled answer must not leave the row and its
    /// `SessionObject` behind for the rest of the session.
    async fn forget_created(
        &self,
        path: &OwnedObjectPath,
        generation: u64,
        server: &zbus::ObjectServer,
    ) {
        if self.forget_rows(path, generation) {
            if let Err(error) = server.remove::<SessionObject, _>(path).await {
                tracing::warn!(
                    "input capture: could not take a failed session off the bus: {error}"
                );
            }
        }
    }

    async fn consent(&self, app_id: &str, capabilities: u32) -> Result<u32, String> {
        let (reply, answer) = async_channel::bounded(1);
        self.sender
            .send(Message::StartInputCapture {
                app_id: app_id.to_owned(),
                capabilities,
                reply,
            })
            .map_err(|_| "the compositor is not listening".to_owned())?;
        answer
            .recv()
            .await
            .map_err(|_| "the compositor did not answer".to_owned())?
    }

    async fn start_session(
        &self,
        path: &OwnedObjectPath,
        app_id: &str,
        capabilities: u32,
    ) -> (u32, HashMap<String, OwnedVariant>) {
        let capabilities = capabilities & SUPPORTED_CAPABILITIES;
        if capabilities == 0 {
            return (RESPONSE_FAILED, HashMap::new());
        }
        let generation = {
            let state = crate::dbus_util::lock_unpoisoned(&self.shared.0);
            let Some(session) = state.sessions.get(path) else {
                return (RESPONSE_FAILED, HashMap::new());
            };
            if session.app_id != app_id || session.started {
                return (RESPONSE_FAILED, HashMap::new());
            }
            session.generation
        };
        let granted = match self.consent(app_id, capabilities).await {
            Ok(granted) => granted & capabilities,
            Err(error) => {
                tracing::warn!("input capture: {error}");
                return (RESPONSE_CANCELLED, HashMap::new());
            }
        };
        let mut state = crate::dbus_util::lock_unpoisoned(&self.shared.0);
        let Some(session) = state.sessions.get_mut(path) else {
            return (RESPONSE_CANCELLED, HashMap::new());
        };
        if session.app_id != app_id || session.started || session.generation != generation {
            return (RESPONSE_FAILED, HashMap::new());
        }
        // The clipboard answer, as on the remote-desktop side: what the
        // session asked for through `RequestClipboard` before Start, frozen
        // into the grant. Written down before the answer goes out, because
        // the answer is what lets the application start using it and the
        // checks are made against this row.
        let clipboard = {
            let mut shared = crate::dbus_util::lock_unpoisoned(&self.sessions);
            match shared.sessions.get_mut(path) {
                Some(portal) => {
                    let asked = portal.clipboard_requested();
                    if portal.record_input_capture_start(asked) {
                        asked
                    } else {
                        tracing::warn!("input capture: refusing to start {path} a second time");
                        return (RESPONSE_CANCELLED, HashMap::new());
                    }
                }
                None => return (RESPONSE_CANCELLED, HashMap::new()),
            }
        };
        session.started = true;
        session.capabilities = granted;
        let mut results = HashMap::new();
        results.insert("capabilities".into(), OwnedVariant::from(granted));
        // Said explicitly either way, as RemoteDesktop.Start says it: the
        // difference between "no" and "this compositor did not think about
        // it" matters for a session pasting into the machine.
        results.insert("clipboard_enabled".into(), OwnedVariant::from(clipboard));
        (RESPONSE_SUCCESS, results)
    }

    fn set_enabled(
        &self,
        path: OwnedObjectPath,
        app_id: &str,
        enabled: bool,
    ) -> (u32, HashMap<String, OwnedVariant>) {
        let mut state = crate::dbus_util::lock_unpoisoned(&self.shared.0);
        let Some(session) = state.sessions.get_mut(&path) else {
            return (RESPONSE_FAILED, HashMap::new());
        };
        if session.app_id != app_id || !session.started || (enabled && !session.eis) {
            return (RESPONSE_FAILED, HashMap::new());
        }
        session.enabled = enabled;
        let generation = session.generation;
        drop(state);
        if !enabled {
            let _ = self.sender.send(Message::DisableInputCapture {
                session: path,
                generation,
            });
        }
        (RESPONSE_SUCCESS, HashMap::new())
    }
}

#[zbus::interface(name = "org.freedesktop.impl.portal.InputCapture")]
impl InputCapture {
    #[zbus(property, name = "SupportedCapabilities")]
    fn supported_capabilities(&self) -> u32 {
        SUPPORTED_CAPABILITIES
    }

    #[zbus(property, name = "version")]
    fn version(&self) -> u32 {
        2
    }

    #[allow(clippy::too_many_arguments)] // Fixed by the portal D-Bus interface.
    async fn create_session(
        &self,
        _handle: ObjectPath<'_>,
        session_handle: ObjectPath<'_>,
        app_id: &str,
        _parent_window: &str,
        options: HashMap<String, OwnedVariant>,
        #[zbus(object_server)] server: &zbus::ObjectServer,
        #[zbus(header)] header: zbus::message::Header<'_>,
    ) -> (u32, HashMap<String, OwnedVariant>) {
        if !self.authenticated(&header) {
            return (RESPONSE_FAILED, HashMap::new());
        }
        let capabilities = options
            .get("capabilities")
            .and_then(|v| u32::try_from(v).ok())
            .unwrap_or(0);
        let path = OwnedObjectPath::from(session_handle);
        let generation = match self
            .create(
                path.clone(),
                app_id,
                server,
                header.sender().map(ToString::to_string),
            )
            .await
        {
            Ok(generation) => generation,
            Err(_) => return (RESPONSE_FAILED, HashMap::new()),
        };
        let (response, results) = self.start_session(&path, app_id, capabilities).await;
        if response != RESPONSE_SUCCESS {
            // One call created the session and started it: a refusal or a
            // cancelled consent has no session left for the frontend to
            // close, so take the row and its bus object back off.
            self.forget_created(&path, generation, server).await;
        }
        (response, results)
    }

    async fn create_session2(
        &self,
        session_handle: ObjectPath<'_>,
        app_id: &str,
        _options: HashMap<String, OwnedVariant>,
        #[zbus(object_server)] server: &zbus::ObjectServer,
        #[zbus(header)] header: zbus::message::Header<'_>,
    ) -> zbus::fdo::Result<HashMap<String, OwnedVariant>> {
        if !self.authenticated(&header) {
            return Err(zbus::fdo::Error::AccessDenied(
                "not the portal frontend".into(),
            ));
        }
        let path = OwnedObjectPath::from(session_handle);
        self.create(
            path,
            app_id,
            server,
            header.sender().map(ToString::to_string),
        )
        .await
        .map_err(zbus::fdo::Error::Failed)?;
        Ok(HashMap::new())
    }

    async fn start(
        &self,
        _handle: ObjectPath<'_>,
        session_handle: ObjectPath<'_>,
        app_id: &str,
        _parent_window: &str,
        options: HashMap<String, OwnedVariant>,
        #[zbus(header)] header: zbus::message::Header<'_>,
    ) -> (u32, HashMap<String, OwnedVariant>) {
        if !self.authenticated(&header) {
            return (RESPONSE_FAILED, HashMap::new());
        }
        let capabilities = options
            .get("capabilities")
            .and_then(|v| u32::try_from(v).ok())
            .unwrap_or(0);
        self.start_session(&OwnedObjectPath::from(session_handle), app_id, capabilities)
            .await
    }

    fn get_zones(
        &self,
        _handle: ObjectPath<'_>,
        session_handle: ObjectPath<'_>,
        app_id: &str,
        _options: HashMap<String, OwnedVariant>,
        #[zbus(header)] header: zbus::message::Header<'_>,
    ) -> (u32, HashMap<String, OwnedVariant>) {
        if !self.authenticated(&header) {
            return (RESPONSE_FAILED, HashMap::new());
        }
        let path = OwnedObjectPath::from(session_handle);
        if self.valid_session(&path, app_id).is_err() {
            return (RESPONSE_FAILED, HashMap::new());
        }
        let state = crate::dbus_util::lock_unpoisoned(&self.shared.0);
        let zones: Vec<(u32, u32, i32, i32)> = state
            .zones
            .iter()
            .map(|z| (z.width, z.height, z.x, z.y))
            .collect();
        let mut results = HashMap::new();
        results.insert("zones".into(), crate::dbus_util::owned(zones));
        results.insert("zone_set".into(), OwnedVariant::from(state.zone_set));
        (RESPONSE_SUCCESS, results)
    }

    #[allow(clippy::too_many_arguments)] // Fixed by the portal D-Bus interface.
    fn set_pointer_barriers(
        &self,
        _handle: ObjectPath<'_>,
        session_handle: ObjectPath<'_>,
        app_id: &str,
        _options: HashMap<String, OwnedVariant>,
        barriers: Vec<HashMap<String, OwnedVariant>>,
        zone_set: u32,
        #[zbus(header)] header: zbus::message::Header<'_>,
    ) -> (u32, HashMap<String, OwnedVariant>) {
        if !self.authenticated(&header) {
            return (RESPONSE_FAILED, HashMap::new());
        }
        let path = OwnedObjectPath::from(session_handle);
        let mut state = crate::dbus_util::lock_unpoisoned(&self.shared.0);
        if state.zone_set != zone_set {
            return (RESPONSE_FAILED, HashMap::new());
        }
        let zones = state.zones.clone();
        let Some(session) = state.sessions.get_mut(&path) else {
            return (RESPONSE_FAILED, HashMap::new());
        };
        if session.app_id != app_id || !session.started {
            return (RESPONSE_FAILED, HashMap::new());
        }
        let mut accepted = Vec::new();
        let mut failed = Vec::new();
        let mut ids = HashSet::new();
        let mut dropped = 0usize;
        for barrier in barriers {
            let id = barrier
                .get("barrier_id")
                .and_then(|v| u32::try_from(v).ok())
                .unwrap_or(0);
            // The cap is tested first, so an oversized request stops costing
            // validation scans the moment it is over instead of paying for
            // every entry it carried. Extras go back by id in
            // `failed_barriers`, the interface's own channel for a barrier
            // that did not make it.
            if accepted.len() >= MAX_BARRIERS_PER_REQUEST {
                dropped += 1;
                failed.push(id);
                continue;
            }
            let position = barrier
                .get("position")
                .and_then(|value| value.try_clone().ok())
                .and_then(|value| <(i32, i32, i32, i32)>::try_from(value).ok());
            let candidate = position.map(|(x1, y1, x2, y2)| Barrier { id, x1, y1, x2, y2 });
            if id == 0
                || !ids.insert(id)
                || candidate.is_none_or(|barrier| !valid_barrier(barrier, &zones))
            {
                failed.push(id);
            } else if let Some(candidate) = candidate {
                accepted.push(candidate);
            }
        }
        if dropped > 0 {
            tracing::warn!(
                "input capture: {app_id:?} set more than {MAX_BARRIERS_PER_REQUEST} barriers at once; {dropped} rejected"
            );
        }
        session.barriers = accepted;
        let mut results = HashMap::new();
        results.insert("failed_barriers".into(), crate::dbus_util::owned(failed));
        (RESPONSE_SUCCESS, results)
    }

    fn enable(
        &self,
        session: ObjectPath<'_>,
        app_id: &str,
        _options: HashMap<String, OwnedVariant>,
        #[zbus(header)] header: zbus::message::Header<'_>,
    ) -> (u32, HashMap<String, OwnedVariant>) {
        if !self.authenticated(&header) {
            return (RESPONSE_FAILED, HashMap::new());
        }
        self.set_enabled(OwnedObjectPath::from(session), app_id, true)
    }

    fn disable(
        &self,
        session: ObjectPath<'_>,
        app_id: &str,
        _options: HashMap<String, OwnedVariant>,
        #[zbus(header)] header: zbus::message::Header<'_>,
    ) -> (u32, HashMap<String, OwnedVariant>) {
        if !self.authenticated(&header) {
            return (RESPONSE_FAILED, HashMap::new());
        }
        self.set_enabled(OwnedObjectPath::from(session), app_id, false)
    }

    fn release(
        &self,
        session: ObjectPath<'_>,
        app_id: &str,
        options: HashMap<String, OwnedVariant>,
        #[zbus(header)] header: zbus::message::Header<'_>,
    ) -> (u32, HashMap<String, OwnedVariant>) {
        if !self.authenticated(&header) {
            return (RESPONSE_FAILED, HashMap::new());
        }
        let path = OwnedObjectPath::from(session);
        if self.valid_session(&path, app_id).is_err() {
            return (RESPONSE_FAILED, HashMap::new());
        }
        let activation_id = options
            .get("activation_id")
            .and_then(|v| u32::try_from(v).ok())
            .unwrap_or(0);
        let generation = crate::dbus_util::lock_unpoisoned(&self.shared.0)
            .sessions
            .get(&path)
            .map(|session| session.generation)
            .unwrap_or(0);
        let _ = self.sender.send(Message::ReleaseInputCapture {
            session: path,
            generation,
            activation_id,
        });
        (RESPONSE_SUCCESS, HashMap::new())
    }

    #[zbus(name = "ConnectToEIS")]
    fn connect_to_eis(
        &self,
        session: ObjectPath<'_>,
        app_id: &str,
        _options: HashMap<String, OwnedVariant>,
        #[zbus(header)] header: zbus::message::Header<'_>,
    ) -> zbus::fdo::Result<zbus::OwnedFd> {
        if !self.authenticated(&header) {
            return Err(zbus::fdo::Error::AccessDenied(
                "not the portal frontend".into(),
            ));
        }
        let path = OwnedObjectPath::from(session);
        let (capabilities, generation) = {
            let mut state = crate::dbus_util::lock_unpoisoned(&self.shared.0);
            let entry = state
                .sessions
                .get_mut(&path)
                .ok_or_else(|| zbus::fdo::Error::InvalidArgs("unknown session".into()))?;
            if entry.app_id != app_id || !entry.started || entry.capabilities == 0 || entry.eis {
                return Err(zbus::fdo::Error::AccessDenied(
                    "session is not ready for EIS".into(),
                ));
            }
            entry.eis = true;
            (entry.capabilities, entry.generation)
        };
        let (theirs, ours) = std::os::unix::net::UnixStream::pair()
            .map_err(|e| zbus::fdo::Error::Failed(e.to_string()))?;
        if self
            .sender
            .send(Message::ConnectInputCaptureEis {
                session: path.clone(),
                generation,
                stream: ours,
                capabilities,
            })
            .is_err()
        {
            if let Some(entry) = crate::dbus_util::lock_unpoisoned(&self.shared.0)
                .sessions
                .get_mut(&path)
                .filter(|entry| entry.generation == generation)
            {
                entry.eis = false;
            }
            return Err(zbus::fdo::Error::Failed(
                "the compositor is not listening".into(),
            ));
        }
        Ok(zbus::OwnedFd::from(OwnedFd::from(theirs)))
    }

    // Declared here for D-Bus introspection; compositor-side `Signals` emits
    // them on the same connection when input state changes.
    #[zbus(signal)]
    async fn disabled(
        emitter: &zbus::object_server::SignalEmitter<'_>,
        session_handle: ObjectPath<'_>,
        options: HashMap<String, zbus::Variant<'_>>,
    ) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn activated(
        emitter: &zbus::object_server::SignalEmitter<'_>,
        session_handle: ObjectPath<'_>,
        options: HashMap<String, zbus::Variant<'_>>,
    ) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn deactivated(
        emitter: &zbus::object_server::SignalEmitter<'_>,
        session_handle: ObjectPath<'_>,
        options: HashMap<String, zbus::Variant<'_>>,
    ) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn zones_changed(
        emitter: &zbus::object_server::SignalEmitter<'_>,
        session_handle: ObjectPath<'_>,
        options: HashMap<String, zbus::Variant<'_>>,
    ) -> zbus::Result<()>;
}

pub fn valid_barrier(barrier: Barrier, zones: &[Zone]) -> bool {
    if barrier.x1 != barrier.x2 && barrier.y1 != barrier.y2 {
        return false;
    }
    if barrier.x1 == barrier.x2 && barrier.y1 == barrier.y2 {
        return false;
    }
    zones.iter().enumerate().any(|(index, zone)| {
        let left = zone.x;
        let right = zone.x.saturating_add_unsigned(zone.width);
        let top = zone.y;
        let bottom = zone.y.saturating_add_unsigned(zone.height);
        if barrier.x1 == barrier.x2 {
            let edge = barrier.x1 == left || barrier.x1 == right;
            let adjacent = zones.iter().enumerate().any(|(other_index, other)| {
                if index == other_index {
                    return false;
                }
                let other_left = other.x;
                let other_right = other.x.saturating_add_unsigned(other.width);
                let opposite = (barrier.x1 == left && other_right == barrier.x1)
                    || (barrier.x1 == right && other_left == barrier.x1);
                opposite
                    && ranges_overlap(
                        barrier.y1,
                        barrier.y2,
                        other.y,
                        other.y.saturating_add_unsigned(other.height),
                    )
            });
            edge && !adjacent
                && barrier.y1.min(barrier.y2) >= top
                && barrier.y1.max(barrier.y2) <= bottom
        } else {
            let edge = barrier.y1 == top || barrier.y1 == bottom;
            let adjacent = zones.iter().enumerate().any(|(other_index, other)| {
                if index == other_index {
                    return false;
                }
                let other_top = other.y;
                let other_bottom = other.y.saturating_add_unsigned(other.height);
                let opposite = (barrier.y1 == top && other_bottom == barrier.y1)
                    || (barrier.y1 == bottom && other_top == barrier.y1);
                opposite
                    && ranges_overlap(
                        barrier.x1,
                        barrier.x2,
                        other.x,
                        other.x.saturating_add_unsigned(other.width),
                    )
            });
            edge && !adjacent
                && barrier.x1.min(barrier.x2) >= left
                && barrier.x1.max(barrier.x2) <= right
        }
    })
}

fn ranges_overlap(a1: i32, a2: i32, b1: i32, b2: i32) -> bool {
    a1.min(a2) < b1.max(b2) && b1.min(b2) < a1.max(a2)
}

#[derive(Default)]
pub struct Connections {
    live: HashMap<OwnedObjectPath, Connection>,
    active: Option<Active>,
    next_activation: u32,
    /// The Ctrl and Alt keycodes currently held — both sides of each, which is
    /// what the two flags below are made of.
    ///
    /// Ctrl and Alt exist twice on a keyboard and each side is its own
    /// keycode, while the flags answer "is Ctrl (or Alt) held". Kept as a set
    /// so that letting go of one side cannot clear a modifier the other side
    /// is still holding — see `note_chord_modifier`.
    chord_keys: HashSet<u32>,
    ctrl: bool,
    alt: bool,
    down_keys: HashSet<u32>,
    down_buttons: HashSet<u32>,
    suppressed_keys: HashSet<u32>,
    suppressed_buttons: HashSet<u32>,
    modifiers: Option<smithay::input::keyboard::SerializedMods>,
}

impl Connections {
    /// Move the chord flags by the modifier key that was pressed or released.
    ///
    /// The left and right Ctrl (and Alt) are separate keycodes that both mean
    /// "Ctrl" (or "Alt") to the chord. A single bool per modifier was cleared
    /// by the release of *either* side, so a user holding both sides — or
    /// merely letting go of the right-hand one first — disarmed the emergency
    /// escape chord while the modifier was still down.
    fn note_chord_modifier(&mut self, code: u32, pressed: bool) {
        const LEFT_CTRL: u32 = 29;
        const RIGHT_CTRL: u32 = 97;
        const LEFT_ALT: u32 = 56;
        const RIGHT_ALT: u32 = 100;
        if !matches!(code, LEFT_CTRL | RIGHT_CTRL | LEFT_ALT | RIGHT_ALT) {
            return;
        }
        if pressed {
            self.chord_keys.insert(code);
        } else {
            self.chord_keys.remove(&code);
        }
        self.ctrl = self.chord_keys.contains(&LEFT_CTRL) || self.chord_keys.contains(&RIGHT_CTRL);
        self.alt = self.chord_keys.contains(&LEFT_ALT) || self.chord_keys.contains(&RIGHT_ALT);
    }

    /// Forget every modifier the chord was armed with.
    ///
    /// Called where a capture ends: the flags latch the last transition seen
    /// while one was active, and a session that ends under `Ctrl+Alt+Escape`
    /// leaves both set, so the next lone Escape would re-fire the chord.
    fn clear_chord_modifiers(&mut self) {
        self.chord_keys.clear();
        self.ctrl = false;
        self.alt = false;
    }

    /// Drop a key suppression a press has made moot.
    ///
    /// `suppressed_keys` holds the physical release of a key a capture was
    /// still holding when it ended: the release is the capture's to swallow so
    /// the focused client is never handed a release for a press it did not
    /// see. A release only comes once per press, so a *press* of the same
    /// keycode means the record can never be closed — the device went away, or
    /// the session was torn down mid-hold. Keeping the record would swallow the
    /// new press's release instead and leave the key stuck down in whatever
    /// client received the press.
    fn forget_lost_key_release(&mut self, code: u32) {
        self.suppressed_keys.remove(&code);
    }

    /// The button half of [`Connections::forget_lost_key_release`].
    fn forget_lost_button_release(&mut self, button: u32) {
        self.suppressed_buttons.remove(&button);
    }
}

struct Connection {
    generation: u64,
    token: RegistrationToken,
    connection: Option<reis::request::Connection>,
    devices: Vec<Device>,
    ready: HashSet<Device>,
    capabilities: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CaptureRoute {
    /// Consumed by the active input-capture session.
    Intercepted,
    /// Dispatched locally using normal seat modifier state.
    Local,
    /// Dispatched locally for an `allow_input_capture+` binding using the live
    /// modifiers held during capture, restoring local modifiers afterwards.
    AllowedBinding,
}

#[derive(Clone)]
struct Active {
    session: OwnedObjectPath,
    generation: u64,
    id: u32,
    ignored_keys: HashSet<u32>,
    ignored_buttons: HashSet<u32>,
    /// Keys and buttons whose press bypassed capture via `allow_input_capture+`
    /// so their matching release also goes to the local path instead of EIS.
    allowed_keys: HashSet<u32>,
    allowed_buttons: HashSet<u32>,
    captured_keys: HashSet<u32>,
    captured_buttons: HashSet<u32>,
    last_absolute: Option<Point<f64, Logical>>,
    modifiers: ModifiersState,
}

impl Active {
    fn note_allowed_key(&mut self, code: u32) {
        self.allowed_keys.insert(code);
    }

    fn take_allowed_key(&mut self, code: u32) -> bool {
        self.allowed_keys.remove(&code)
    }

    fn note_allowed_button(&mut self, button: u32) {
        self.allowed_buttons.insert(button);
    }

    fn take_allowed_button(&mut self, button: u32) -> bool {
        self.allowed_buttons.remove(&button)
    }
}

impl crate::state::ViewportState {
    pub fn refresh_input_capture_zones(&mut self) {
        let zones = self
            .space
            .outputs()
            .filter_map(|output| self.space.output_geometry(output))
            .filter_map(|geometry| {
                Some(Zone {
                    width: u32::try_from(geometry.size.w).ok()?,
                    height: u32::try_from(geometry.size.h).ok()?,
                    x: geometry.loc.x,
                    y: geometry.loc.y,
                })
            })
            .collect();
        let changed = self.input_capture_shared.update_zones(zones);
        if !changed.is_empty() {
            self.deactivate_input_capture();
            for session in changed {
                self.input_capture_signals.zones_changed(&session);
            }
        }
    }

    pub fn connect_input_capture_eis(
        &mut self,
        session: OwnedObjectPath,
        generation: u64,
        stream: std::os::unix::net::UnixStream,
        capabilities: u32,
    ) {
        if !self.input_capture_session_is(&session, generation, true) {
            return;
        }
        if self
            .input_capture_connections
            .active
            .as_ref()
            .is_some_and(|active| active.session == session)
        {
            self.deactivate_input_capture();
        }
        if let Some(previous) = self.input_capture_connections.live.remove(&session) {
            self.loop_handle.remove(previous.token);
        }
        let context = match eis::Context::new(stream) {
            Ok(context) => context,
            Err(error) => {
                tracing::warn!("input capture: could not create EI context: {error}");
                if let Some(entry) = crate::dbus_util::lock_unpoisoned(&self.input_capture_shared.0)
                    .sessions
                    .get_mut(&session)
                {
                    entry.eis = false;
                }
                return;
            }
        };
        let source = EisRequestSource::new(context, 1);
        let source_session = session.clone();
        let token = match self
            .loop_handle
            .insert_source(source, move |event, connection, state| {
                state.input_capture_eis_event(&source_session, event, connection)
            }) {
            Ok(token) => token,
            Err(error) => {
                tracing::warn!("input capture: could not watch EI socket: {error}");
                if let Some(entry) = crate::dbus_util::lock_unpoisoned(&self.input_capture_shared.0)
                    .sessions
                    .get_mut(&session)
                {
                    entry.eis = false;
                }
                return;
            }
        };
        self.input_capture_connections.live.insert(
            session,
            Connection {
                generation,
                token,
                connection: None,
                devices: Vec::new(),
                ready: HashSet::new(),
                capabilities,
            },
        );
    }

    fn input_capture_eis_event(
        &mut self,
        session: &OwnedObjectPath,
        event: Result<EisRequestSourceEvent, reis::Error>,
        connection: &mut reis::request::Connection,
    ) -> std::io::Result<PostAction> {
        let event = match event {
            Ok(event) => event,
            Err(error) => {
                tracing::warn!("input capture: EI protocol error: {error}");
                self.input_capture_disconnected(session);
                return Ok(PostAction::Remove);
            }
        };
        match event {
            EisRequestSourceEvent::Connected => {
                if connection.context_type() != eis::handshake::ContextType::Receiver {
                    connection.disconnected(
                        eis::connection::DisconnectReason::Protocol,
                        Some("InputCapture requires a receiver context"),
                    );
                    self.input_capture_disconnected(session);
                    return Ok(PostAction::Remove);
                }
                let capabilities = self
                    .input_capture_connections
                    .live
                    .get(session)
                    .map(|c| c.capabilities)
                    .unwrap_or(0);
                let mut flags = BitFlags::empty();
                if capabilities & KEYBOARD != 0 {
                    flags |= DeviceCapability::Keyboard;
                }
                if capabilities & POINTER != 0 {
                    flags |= DeviceCapability::Pointer
                        | DeviceCapability::Button
                        | DeviceCapability::Scroll;
                }
                let _ = connection.add_seat(Some("Viewport input capture"), flags);
                if let Some(live) = self.input_capture_connections.live.get_mut(session) {
                    live.connection = Some(connection.clone());
                }
                flush_ei(connection)?;
            }
            EisRequestSourceEvent::Request(EisRequest::Bind(bind)) => {
                let capabilities = self
                    .input_capture_connections
                    .live
                    .get(session)
                    .map(|c| c.capabilities)
                    .unwrap_or(0);
                let mut devices = Vec::new();
                if capabilities & POINTER != 0
                    && bind.capabilities.contains(DeviceCapability::Pointer)
                {
                    let mut flags: BitFlags<DeviceCapability> = DeviceCapability::Pointer.into();
                    if bind.capabilities.contains(DeviceCapability::Button) {
                        flags |= DeviceCapability::Button;
                    }
                    if bind.capabilities.contains(DeviceCapability::Scroll) {
                        flags |= DeviceCapability::Scroll;
                    }
                    let device = bind.seat.add_device(
                        Some("Viewport captured pointer"),
                        eis::device::DeviceType::Virtual,
                        flags,
                        |_| {},
                    );
                    device.resumed();
                    devices.push(device);
                }
                if capabilities & KEYBOARD != 0
                    && bind.capabilities.contains(DeviceCapability::Keyboard)
                {
                    if let Some(keyboard) = self.seat.get_keyboard() {
                        let device = keyboard.with_xkb_state(self, |xkb| {
                            let keymap = KeymapFile::new(unsafe {
                                crate::dbus_util::lock_unpoisoned(xkb.xkb()).keymap()
                            });
                            bind.seat.add_device(
                                Some("Viewport captured keyboard"),
                                eis::device::DeviceType::Virtual,
                                DeviceCapability::Keyboard.into(),
                                |device| {
                                    if let Some(interface) = device.interface::<eis::Keyboard>() {
                                        if let Err(e) = keymap.with_fd(false, |fd, size| {
                                            interface.keymap(
                                                eis::keyboard::KeymapType::Xkb,
                                                size as u32,
                                                fd,
                                            )
                                        }) {
                                            tracing::warn!(
                                                "input capture: could not share XKB keymap fd: {e}"
                                            );
                                        }
                                    }
                                },
                            )
                        });
                        device.resumed();
                        devices.push(device);
                    }
                }
                if let Some(live) = self.input_capture_connections.live.get_mut(session) {
                    live.devices.extend(devices);
                }
                flush_ei(connection)?;
            }
            EisRequestSourceEvent::Request(EisRequest::DeviceClosed(closed)) => {
                closed.device.remove();
                if let Some(live) = self.input_capture_connections.live.get_mut(session) {
                    live.devices.retain(|device| device != &closed.device);
                    live.ready.remove(&closed.device);
                }
                flush_ei(connection)?;
            }
            EisRequestSourceEvent::Request(EisRequest::Ready(ready)) => {
                if let Some(live) = self.input_capture_connections.live.get_mut(session) {
                    live.ready.insert(ready.device.clone());
                }
                self.prime_input_capture_modifiers(session, &ready.device);
            }
            EisRequestSourceEvent::Request(EisRequest::Disconnect) => {
                self.input_capture_disconnected(session);
                return Ok(PostAction::Remove);
            }
            EisRequestSourceEvent::Request(_) => {}
        }
        Ok(PostAction::Continue)
    }

    fn input_capture_disconnected(&mut self, session: &OwnedObjectPath) {
        let generation = self
            .input_capture_connections
            .live
            .get(session)
            .map(|live| live.generation);
        if self
            .input_capture_connections
            .active
            .as_ref()
            .is_some_and(|active| &active.session == session)
        {
            self.deactivate_input_capture();
        }
        if let Some(live) = self.input_capture_connections.live.remove(session) {
            // The source owns the EI socket and its callback is bound to this
            // session path, so leaving it in the loop keeps the fd open and
            // lets the dead connection's events be dispatched into whatever
            // `live` entry a reconnect for the same path creates next. Every
            // teardown funnels through here — the flush failures in
            // `deactivate_input_capture`, the input path, the modifier prime and
            // the modifier broadcast — so the removal belongs here, next to
            // `revoke_input_capture`'s and `connect_input_capture_eis`'s.
            // From the source's own callback calloop has already scheduled the
            // removal itself; removing it again is a no-op.
            self.loop_handle.remove(live.token);
        }
        // The suppressions `deactivate_input_capture` may have just opened stay
        // where they are. They are the physical releases of the keys and
        // buttons the dead session was still holding, and swallowing them is
        // what keeps the focused client from being handed a release for a
        // press it never saw. They are keyed by keycode rather than by
        // session, so clearing them here threw away the pending releases of a
        // live desk along with the dead session's — every one of them then
        // arrived at a local client as an orphan release. A record whose
        // release never comes is dropped by the next press of that key
        // (`forget_lost_key_release`), which is the only thing that can prove
        // it can never be closed.
        if let Some(entry) = crate::dbus_util::lock_unpoisoned(&self.input_capture_shared.0)
            .sessions
            .get_mut(session)
            .filter(|entry| Some(entry.generation) == generation)
        {
            entry.eis = false;
            entry.enabled = false;
        }
        self.input_capture_signals.disabled(session);
    }

    pub fn revoke_input_capture(
        &mut self,
        session: &OwnedObjectPath,
        generation: u64,
        remove_session: bool,
    ) {
        let shared_matches = self.input_capture_session_is(session, generation, false);
        let live_matches = self
            .input_capture_connections
            .live
            .get(session)
            .is_some_and(|live| live.generation == generation);
        if !shared_matches && !live_matches {
            return;
        }
        if self
            .input_capture_connections
            .active
            .as_ref()
            .is_some_and(|active| &active.session == session && active.generation == generation)
        {
            self.deactivate_input_capture();
        }
        if live_matches {
            if let Some(live) = self.input_capture_connections.live.remove(session) {
                self.loop_handle.remove(live.token);
            }
        }
        if remove_session {
            self.input_capture_shared.remove(session, generation);
        }
    }

    pub fn disable_input_capture(&mut self, session: &OwnedObjectPath, generation: u64) {
        if !self.input_capture_session_is(session, generation, false) {
            return;
        }
        if self
            .input_capture_connections
            .active
            .as_ref()
            .is_some_and(|active| &active.session == session && active.generation == generation)
        {
            self.deactivate_input_capture();
        }
        self.input_capture_signals.disabled(session);
    }

    pub fn suspend_input_capture(&mut self) {
        let sessions = {
            let mut shared = crate::dbus_util::lock_unpoisoned(&self.input_capture_shared.0);
            shared
                .sessions
                .iter_mut()
                .filter_map(|(path, session)| {
                    let was_enabled = session.enabled;
                    session.enabled = false;
                    was_enabled.then(|| path.clone())
                })
                .collect::<Vec<_>>()
        };
        self.deactivate_input_capture();
        for session in sessions {
            self.input_capture_signals.disabled(&session);
        }
    }

    pub fn release_input_capture(
        &mut self,
        session: &OwnedObjectPath,
        generation: u64,
        activation_id: u32,
    ) {
        if !self.input_capture_session_is(session, generation, false) {
            return;
        }
        if self
            .input_capture_connections
            .active
            .as_ref()
            .is_some_and(|active| {
                &active.session == session
                    && active.generation == generation
                    && active.id == activation_id
            })
        {
            self.deactivate_input_capture();
        }
    }

    fn input_capture_session_is(
        &self,
        session: &OwnedObjectPath,
        generation: u64,
        require_eis: bool,
    ) -> bool {
        crate::dbus_util::lock_unpoisoned(&self.input_capture_shared.0)
            .sessions
            .get(session)
            .is_some_and(|entry| {
                session_generation_matches(entry, generation) && (!require_eis || entry.eis)
            })
    }

    /// Let go, in the seat, of keys a capture was holding.
    ///
    /// `captured_keys` are XKB keycodes; the seat's `input` takes evdev ones,
    /// eight apart. The release is intercepted, so it clears the seat's
    /// pressed set without being forwarded to a client — the physical release
    /// that will follow is swallowed into `suppressed_keys`, and nothing else
    /// would ever clear it.
    fn release_seat_keys(&mut self, keys: impl IntoIterator<Item = u32>) {
        let Some(keyboard) = self.seat.get_keyboard() else {
            return;
        };
        for code in keys {
            keyboard.input::<(), _>(
                self,
                smithay::input::keyboard::Keycode::new(code.saturating_add(8)),
                KeyState::Released,
                SERIAL_COUNTER.next_serial(),
                smithay::backend::input::InputTime::now(),
                |_, _, _| FilterResult::Intercept(()),
            );
        }
    }

    /// Let go, in the peer, of every key and button the capture is still
    /// holding, and bring its modifier state up to date, before it is told to
    /// stop emulating.
    ///
    /// The state that stays latched is the peer's, and the protocol puts the
    /// job of clearing it on this side: `stop_emulating` only marks the end of
    /// a sequence, and "a client should send the corresponding events before
    /// stop_emulating to avoid any ambiguity on event interpretation". A
    /// capture that ends mid-chord — the barrier crossed back through,
    /// `Ctrl+Alt+Escape`, the session suspended or disabled — otherwise leaves
    /// the remote session convinced the key is still down, repeating it into
    /// whatever has focus there.
    fn release_peer_input(live: &Connection, active: &Active) {
        let Some(connection) = live.connection.as_ref() else {
            // Nothing this capture sent ever reached the wire: the connection
            // is set before the peer's first device, so an absent one means
            // there was no device to send to either.
            return;
        };
        let mut modifiers = active.modifiers.serialized;
        modifiers.depressed = 0;
        let time = smithay::backend::input::InputTime::now().micros();
        for device in &live.ready {
            if device.has_capability(DeviceCapability::Keyboard) {
                if let Some(keyboard) = device.interface::<eis::Keyboard>() {
                    for code in &active.captured_keys {
                        keyboard.key(*code, eis::keyboard::KeyState::Released);
                    }
                    // Not the seat's state: the local keyboard has already let
                    // go and its release is the capture's to swallow, but the
                    // peer was never told the modifiers the capture held came
                    // up. Locked, latched and the group are the desk's, not the
                    // capture's — a Caps Lock lit before the session stays lit.
                    send_keyboard_modifiers(Some(connection), &keyboard, modifiers);
                    device.frame(time);
                }
            }
            if !active.captured_buttons.is_empty()
                && device.has_capability(DeviceCapability::Button)
            {
                if let Some(button) = device.interface::<eis::Button>() {
                    for code in &active.captured_buttons {
                        button.button(*code, eis::button::ButtonState::Released);
                    }
                    device.frame(time);
                }
            }
        }
    }

    pub fn deactivate_input_capture(&mut self) {
        let Some(active) = self.input_capture_connections.active.take() else {
            return;
        };
        self.input_capture_connections.modifiers = None;
        // The chord flags latch the last modifier transition seen while a
        // capture was active, and nothing else ever clears them. A session
        // that ends under Ctrl+Alt+Escape — the chord the capture consumes
        // itself — leaves both set, and the next lone Escape then re-fires the
        // chord: it is swallowed instead of reaching the focused client, and
        // every enabled session is suspended with no modifier held at all.
        // The set the flags are derived from is forgotten with them, or the
        // release of one side would put the flag back.
        self.input_capture_connections.clear_chord_modifiers();
        // The keys the capture was still holding: let go of them in the seat
        // before their physical releases are swallowed. Every press went into
        // the seat with the event intercepted, so a key left there keeps its
        // modifier alive into the next local keystroke and absorbs its own next
        // press.
        self.release_seat_keys(active.captured_keys.iter().copied());
        self.input_capture_connections
            .suppressed_keys
            .extend(active.captured_keys.iter().copied());
        self.input_capture_connections
            .suppressed_buttons
            .extend(active.captured_buttons.iter().copied());
        let mut flush_failed = false;
        if let Some(live) = self
            .input_capture_connections
            .live
            .get(&active.session)
            .filter(|live| live.generation == active.generation)
        {
            // Before the stop: what the peer is still holding has no release
            // coming, and `stop_emulating` does not clear it.
            Self::release_peer_input(live, &active);
            for device in &live.ready {
                device.stop_emulating();
            }
            if let Some(connection) = &live.connection {
                if let Err(e) = flush_ei(connection) {
                    tracing::warn!("input capture: flush on deactivate failed: {e}");
                    flush_failed = true;
                }
            }
        }
        if flush_failed {
            self.input_capture_disconnected(&active.session);
        }
        let cursor = self
            .seat
            .get_pointer()
            .map(|p| p.current_location())
            .unwrap_or_default();
        self.input_capture_signals
            .deactivated(&active.session, active.id, cursor);
    }

    fn activate_input_capture(
        &mut self,
        session: OwnedObjectPath,
        barrier_id: u32,
        cursor: Point<f64, Logical>,
        last_absolute: Option<Point<f64, Logical>>,
    ) -> bool {
        let Some(live) = self.input_capture_connections.live.get(&session) else {
            return false;
        };
        if live.ready.is_empty() {
            return false;
        }
        let generation = live.generation;
        self.input_capture_connections.next_activation = self
            .input_capture_connections
            .next_activation
            .wrapping_add(1)
            .max(1);
        let id = self.input_capture_connections.next_activation;
        for device in &live.ready {
            device.start_emulating(id);
        }
        if let Some(connection) = &live.connection {
            if let Err(e) = flush_ei(connection) {
                tracing::warn!("input capture: flush on activate failed: {e}");
                self.input_capture_disconnected(&session);
                return false;
            }
        }
        let modifiers = self
            .seat
            .get_keyboard()
            .map(|keyboard| keyboard.modifier_state())
            .unwrap_or_default();
        self.input_capture_connections.active = Some(Active {
            session: session.clone(),
            generation,
            id,
            ignored_keys: self.input_capture_connections.down_keys.clone(),
            ignored_buttons: self.input_capture_connections.down_buttons.clone(),
            allowed_keys: HashSet::new(),
            allowed_buttons: HashSet::new(),
            captured_keys: HashSet::new(),
            captured_buttons: HashSet::new(),
            last_absolute,
            modifiers,
        });
        self.broadcast_input_capture_modifiers(modifiers.serialized);
        self.input_capture_signals
            .activated(&session, id, cursor, barrier_id);
        true
    }

    pub fn process_local_input_event<I: InputBackend>(&mut self, event: InputEvent<I>) {
        match self.intercept_input_capture(&event) {
            CaptureRoute::Intercepted => {
                // The event was the capture's, so `process_input_event` — where
                // the idle deadlines normally move — never saw it. A captured
                // keystroke or motion is still somebody using the desk; without
                // this the blank and lock deadlines run down under the person
                // typing mid-capture.
                self.note_input_activity(&event);
                return;
            }
            CaptureRoute::Local => {
                // The local path moves the seat's modifiers itself, and the
                // capture's snapshot was holding the ones that were down when
                // it began: a key held across activation comes back up here,
                // and `sync_input_capture_modifiers` would otherwise keep
                // broadcasting it to the peer and `capture_allows_key` keep
                // matching chords written with it. Sample the state the
                // delivery starts from so the snapshot can follow the one
                // transition it makes.
                let before = self
                    .seat
                    .get_keyboard()
                    .map(|keyboard| keyboard.modifier_state());
                self.process_input_event(event);
                if let Some(before) = before {
                    self.adopt_local_modifier_transition(before);
                }
            }
            CaptureRoute::AllowedBinding => {
                // Evaluate the allowed binding against the live modifiers held
                // during capture, then put the local modifier state back.
                //
                // The binding can end the capture from inside this call: a
                // `lock` chord runs `lock_with_shell`, which suspends it. Its
                // teardown only lets go of the keys the capture was holding, so
                // the restore cannot be conditioned on the capture still being
                // there — a modifier the capture toggled (Caps Lock, Num Lock)
                // is in the mask lent to the seat below and nowhere else, and
                // would otherwise be left in the seat for good.
                //
                // What that teardown does clear is every key the seat has down
                // (`release_held_keys`), which is exactly what a depressed
                // modifier in the snapshot is: putting one back would depress a
                // key that is already up, and its physical release is swallowed.
                // A depressed modifier therefore only goes back if the seat
                // still has it.
                let restore = self
                    .input_capture_connections
                    .active
                    .as_ref()
                    .map(|active| active.modifiers)
                    .and_then(|capture| {
                        let keyboard = self.seat.get_keyboard()?;
                        let local = keyboard.modifier_state();
                        keyboard.set_modifier_state(capture);
                        Some((keyboard, local))
                    });
                self.process_input_event(event);
                if let Some((keyboard, local)) = restore {
                    let now = keyboard.modifier_state();
                    keyboard.set_modifier_state(ModifiersState {
                        ctrl: local.ctrl && now.ctrl,
                        alt: local.alt && now.alt,
                        shift: local.shift && now.shift,
                        logo: local.logo && now.logo,
                        iso_level3_shift: local.iso_level3_shift && now.iso_level3_shift,
                        iso_level5_shift: local.iso_level5_shift && now.iso_level5_shift,
                        caps_lock: local.caps_lock,
                        num_lock: local.num_lock,
                        serialized: local.serialized,
                    });
                }
            }
        }
        self.sync_input_capture_modifiers();
    }

    /// Whether a binding that asks to fire during capture matches this key.
    ///
    /// The event is offered to the bindings before the capture takes it: a
    /// chord marked `allow_input_capture+` still belongs to the desk while a
    /// client holds the input. Only a press is offered; its matching release
    /// is tracked in `active.allowed_keys` so it reaches the local path rather
    /// than leaking to EIS.
    ///
    /// The keysym is read off the seat's xkb state the same way the seat
    /// filter reads it — the unmodified symbol, so a chord is written
    /// `Mod4+q` and still matches under Shift. Modifiers come from
    /// `active.modifiers`, which tracks keys pressed during capture.
    fn capture_allows_key<I: InputBackend>(&mut self, event: &I::KeyboardKeyEvent) -> bool {
        let Some(modifiers) = self
            .input_capture_connections
            .active
            .as_ref()
            .map(|active| active.modifiers)
        else {
            return false;
        };
        let Some(keyboard) = self.seat.get_keyboard() else {
            return false;
        };
        let keysym = keyboard.with_xkb_state(self, |ctx| {
            smithay::input::keyboard::KeysymHandle::new(ctx.xkb(), event.key_code())
                .raw_latin_sym_or_raw_current_sym()
                .map(|sym| sym.raw())
        });
        let Some(keysym) = keysym else {
            return false;
        };
        crate::binding::find_binding(
            &self.bindings,
            &modifiers,
            keysym,
            &self.binding_mode,
            false,
            false,
            self.current_input_device.as_deref(),
        )
        .is_some_and(|bound| bound.allow_input_capture)
    }

    /// Whether a binding that asks to fire during capture matches this button.
    fn capture_allows_button<I: InputBackend>(&mut self, event: &I::PointerButtonEvent) -> bool {
        let Some(modifiers) = self
            .input_capture_connections
            .active
            .as_ref()
            .map(|active| active.modifiers)
        else {
            return false;
        };
        crate::binding::find_button(
            &self.bindings,
            &modifiers,
            event.button_code(),
            &self.binding_mode,
            false,
            false,
            self.current_input_device.as_deref(),
        )
        .is_some_and(|bound| bound.allow_input_capture)
    }

    fn intercept_input_capture<I: InputBackend>(&mut self, event: &InputEvent<I>) -> CaptureRoute {
        if self.locked {
            self.deactivate_input_capture();
            // The locked path is not allowed to touch the seat, but a release
            // that arrives here still has to close the record its press
            // opened. Leaving it behind means the next press after the screen
            // is unlocked finds the suppression, and its release is swallowed
            // by a lock screen that never saw it.
            //
            // The chord flags are kept honest here for the same reason: they
            // are otherwise updated only on the path below, so a Ctrl and Alt
            // held and let go under the lock screen stayed latched, and the
            // first Escape after unlocking re-fired the chord with no modifier
            // down at all — suspending every enabled session on a lone Escape.
            //
            // `down_keys`/`down_buttons` are the physically-down state
            // `activate_input_capture` copies into `ignored_keys`/
            // `ignored_buttons`, so the same bookkeeping has to happen here.
            // Only the unlocked path used to maintain it: a key held when the
            // screen locked and let go under it stayed in the set, so the next
            // activation read it as held across the boundary, and the release
            // of its captured press matched `ignored_keys` first and was routed
            // Local. EIS kept the key down while the local client was handed a
            // release it never saw pressed.
            match event {
                InputEvent::Keyboard { event } => {
                    let code = event.key_code().raw().saturating_sub(8);
                    let pressed = event.state() == KeyState::Pressed;
                    self.input_capture_connections
                        .note_chord_modifier(code, pressed);
                    if pressed {
                        self.input_capture_connections.forget_lost_key_release(code);
                        self.input_capture_connections.down_keys.insert(code);
                    } else {
                        self.input_capture_connections.down_keys.remove(&code);
                        self.input_capture_connections.suppressed_keys.remove(&code);
                    }
                }
                InputEvent::PointerButton { event } => {
                    let button = event.button_code();
                    if event.state() == ButtonState::Pressed {
                        self.input_capture_connections
                            .forget_lost_button_release(button);
                        self.input_capture_connections.down_buttons.insert(button);
                    } else {
                        self.input_capture_connections.down_buttons.remove(&button);
                        self.input_capture_connections
                            .suppressed_buttons
                            .remove(&button);
                    }
                }
                _ => {}
            }
            return CaptureRoute::Local;
        }
        if let InputEvent::Keyboard { event } = event {
            let code = event.key_code().raw().saturating_sub(8);
            let pressed = event.state() == KeyState::Pressed;
            // The modifier flags are updated before anything below can return.
            // A Ctrl or Alt whose release is consumed by the capture
            // bookkeeping (a suppressed key, or one that was already down when
            // capture began) is still physically up; leaving the flag latched
            // let the capture-release chord fire on its own later, with no
            // modifier held at all.
            self.input_capture_connections
                .note_chord_modifier(code, pressed);
            if pressed {
                // A suppression left over from an earlier capture is waiting
                // for a release that never came; the press that just arrived
                // proves it, and this press's release has to get through.
                self.input_capture_connections.forget_lost_key_release(code);
            }
            // A chord that asks to fire during capture is handed back to the
            // local path, which runs the binding and suppresses the key;
            // record it in `allowed_keys` so its release returns locally too
            // instead of leaking as an unmatched release over EIS.
            if pressed && self.capture_allows_key::<I>(event) {
                self.input_capture_connections.down_keys.insert(code);
                if let Some(active) = self.input_capture_connections.active.as_mut() {
                    active.note_allowed_key(code);
                }
                return CaptureRoute::AllowedBinding;
            }
            if pressed {
                self.input_capture_connections.down_keys.insert(code);
            } else {
                self.input_capture_connections.down_keys.remove(&code);
                if self.input_capture_connections.suppressed_keys.remove(&code) {
                    return CaptureRoute::Intercepted;
                }
                if self
                    .input_capture_connections
                    .active
                    .as_mut()
                    .is_some_and(|active| active.take_allowed_key(code))
                {
                    return CaptureRoute::AllowedBinding;
                }
                if self
                    .input_capture_connections
                    .active
                    .as_mut()
                    .is_some_and(|active| active.ignored_keys.remove(&code))
                {
                    // A key that was already down when capture began: its press
                    // went to the local client, so its release has to as well.
                    // Feeding it through `update_input_capture_key` consumed
                    // the transition with an `Intercept`, and the
                    // `process_input_event` this returns into then found no
                    // holder and forwarded nothing — the client that saw the
                    // press never saw the key come back up.
                    return CaptureRoute::Local;
                }
            }
            // The emergency release chord — and only while there is a capture
            // for it to release.
            //
            // With no capture active the keys are the focused client's, the
            // chord included: it used to be read off the modifier flags alone,
            // and the flags are maintained whether or not a session is up, so
            // every `Ctrl+Alt+Escape` typed at a desk with no capture was
            // swallowed and suspended whatever sessions happened to exist. A
            // client holding a shortcuts inhibitor is the same case: it is
            // the only thing receiving keys, and the compositor has no capture
            // to take them back from.
            if code == 1
                && pressed
                && self.input_capture_connections.active.is_some()
                && self.input_capture_connections.ctrl
                && self.input_capture_connections.alt
            {
                self.input_capture_connections.suppressed_keys.insert(code);
                // Deliberately *not* in `captured_keys`, and deliberately not
                // fed into the seat: the chord is the compositor's, so this
                // Escape is never sent over EI. `captured_keys` is what
                // `release_peer_input` sends releases for before the peer is
                // told to stop emulating, and a release for a press the remote
                // session never saw is exactly the unmatched event both sides
                // are told to avoid. The seat needs no record of it either —
                // the press was never put into it — and the physical release
                // that follows is swallowed by `suppressed_keys`.
                self.suspend_input_capture();
                self.sync_input_capture_modifiers();
                return CaptureRoute::Intercepted;
            }
        }
        if let InputEvent::PointerButton { event } = event {
            let button = event.button_code();
            let pressed = event.state() == ButtonState::Pressed;
            if pressed {
                // As for a key above: a press closes a suppression whose
                // release never arrived.
                self.input_capture_connections
                    .forget_lost_button_release(button);
            }
            // A button binding that asks to fire during capture is handed
            // back to the local path, as for a key above.
            if pressed && self.capture_allows_button::<I>(event) {
                self.input_capture_connections.down_buttons.insert(button);
                if let Some(active) = self.input_capture_connections.active.as_mut() {
                    active.note_allowed_button(button);
                }
                return CaptureRoute::AllowedBinding;
            }
            if pressed {
                self.input_capture_connections.down_buttons.insert(button);
            } else {
                self.input_capture_connections.down_buttons.remove(&button);
                if self
                    .input_capture_connections
                    .suppressed_buttons
                    .remove(&button)
                {
                    return CaptureRoute::Intercepted;
                }
                if self
                    .input_capture_connections
                    .active
                    .as_mut()
                    .is_some_and(|active| active.take_allowed_button(button))
                {
                    return CaptureRoute::AllowedBinding;
                }
                if self
                    .input_capture_connections
                    .active
                    .as_mut()
                    .is_some_and(|active| active.ignored_buttons.remove(&button))
                {
                    return CaptureRoute::Local;
                }
            }
        }
        if self.input_capture_connections.active.is_none() {
            let Some(pointer) = self.seat.get_pointer() else {
                return CaptureRoute::Local;
            };
            let from = pointer.current_location();
            let to = match event {
                InputEvent::PointerMotion { event } => from + event.delta(),
                // The whole glass, as the local path reads it: an absolute
                // device names a fraction of the desk, not of whichever output
                // the space happens to iterate first. Folding it onto one
                // output put every captured position on that monitor and left
                // the barriers on the others unreachable.
                InputEvent::PointerMotionAbsolute { event } => {
                    let Some(to) = self.touch_position(event) else {
                        return CaptureRoute::Local;
                    };
                    to
                }
                _ => return CaptureRoute::Local,
            };
            let trigger = {
                let shared = crate::dbus_util::lock_unpoisoned(&self.input_capture_shared.0);
                shared
                    .sessions
                    .iter()
                    .filter(|(_, session)| session.enabled && session.eis)
                    .flat_map(|(path, session)| {
                        session.barriers.iter().map(move |barrier| (path, barrier))
                    })
                    .filter(|(_, barrier)| crosses(**barrier, from, to))
                    // Borrowed rather than an owned copy per barrier: the
                    // key also carries the id, and this runs on every pointer
                    // motion against every barrier in every session.
                    .min_by_key(|(path, barrier)| (path.as_str(), barrier.id))
                    .map(|(path, barrier)| (path.clone(), barrier.id))
            };
            let Some((session, barrier)) = trigger else {
                return CaptureRoute::Local;
            };
            let last_absolute =
                matches!(event, InputEvent::PointerMotionAbsolute { .. }).then_some(from);
            if !self.activate_input_capture(session, barrier, to, last_absolute) {
                return CaptureRoute::Local;
            }
        }
        let active = self
            .input_capture_connections
            .active
            .as_ref()
            .map(|active| active.session.clone());
        let Some(active) = active else {
            return CaptureRoute::Local;
        };
        let capability = match event {
            InputEvent::Keyboard { .. } => DeviceCapability::Keyboard,
            InputEvent::PointerMotion { .. } | InputEvent::PointerMotionAbsolute { .. } => {
                DeviceCapability::Pointer
            }
            InputEvent::PointerButton { .. } => DeviceCapability::Button,
            InputEvent::PointerAxis { .. } => DeviceCapability::Scroll,
            _ => return CaptureRoute::Local,
        };
        // Ask whether any ready device has the capability *before* the key is
        // fed into the seat. `update_input_capture_key` registers it under the
        // seat's MAIN source; `process_input_event` then sees a key that
        // source already holds, skips the filter and forwards nothing — so a
        // session granted only the pointer used to swallow every local
        // keystroke that reached it, reaching neither the remote nor the
        // local client. Without the capability there is nothing to consume, so
        // the local path is left the event untouched.
        let ready_has_capability = self
            .input_capture_connections
            .live
            .get(&active)
            .is_some_and(|live| {
                live.ready
                    .iter()
                    .any(|device| device.has_capability(capability))
            });
        if !ready_has_capability {
            return CaptureRoute::Local;
        }
        let modifiers = match event {
            InputEvent::Keyboard { event } => self.update_input_capture_key::<I>(event),
            _ => None,
        };
        let Some(live) = self.input_capture_connections.live.get(&active) else {
            return CaptureRoute::Local;
        };
        let time = event_time_us(event);
        match event {
            InputEvent::Keyboard { event } => {
                let code = event.key_code().raw().saturating_sub(8);
                if let Some(active) = self.input_capture_connections.active.as_mut() {
                    if event.state() == KeyState::Pressed {
                        active.captured_keys.insert(code);
                    } else {
                        active.captured_keys.remove(&code);
                    }
                }
                if let Some(device) = live.devices.iter().find(|d| {
                    live.ready.contains(*d) && d.has_capability(DeviceCapability::Keyboard)
                }) {
                    if let Some(keyboard) = device.interface::<eis::Keyboard>() {
                        let state = if event.state() == KeyState::Pressed {
                            eis::keyboard::KeyState::Press
                        } else {
                            eis::keyboard::KeyState::Released
                        };
                        keyboard.key(code, state);
                        device.frame(time);
                    }
                }
            }
            InputEvent::PointerMotion { event } => {
                if let Some(device) = live.devices.iter().find(|d| {
                    live.ready.contains(*d) && d.has_capability(DeviceCapability::Pointer)
                }) {
                    if let Some(pointer) = device.interface::<eis::Pointer>() {
                        let delta = event.delta();
                        pointer.motion_relative(delta.x as f32, delta.y as f32);
                        device.frame(time);
                    }
                }
            }
            InputEvent::PointerMotionAbsolute { event } => {
                // Read on the whole glass, as the barrier above read it, so
                // the delta the peer gets is the move the desk would have made
                // with the pointer on whichever monitor the device names.
                if let Some(to) = self.touch_position(event) {
                    let cursor = self
                        .seat
                        .get_pointer()
                        .map(|pointer| pointer.current_location())
                        .unwrap_or(to);
                    let from = self
                        .input_capture_connections
                        .active
                        .as_mut()
                        .and_then(|active| active.last_absolute.replace(to))
                        .unwrap_or(cursor);
                    let delta = to - from;
                    if let Some(device) = live.devices.iter().find(|d| {
                        live.ready.contains(*d) && d.has_capability(DeviceCapability::Pointer)
                    }) {
                        if let Some(pointer) = device.interface::<eis::Pointer>() {
                            pointer.motion_relative(delta.x as f32, delta.y as f32);
                            device.frame(time);
                        }
                    }
                }
            }
            InputEvent::PointerButton { event } => {
                let code = event.button_code();
                if let Some(active) = self.input_capture_connections.active.as_mut() {
                    if event.state() == ButtonState::Pressed {
                        active.captured_buttons.insert(code);
                    } else {
                        active.captured_buttons.remove(&code);
                    }
                }
                if let Some(device) = live
                    .devices
                    .iter()
                    .find(|d| live.ready.contains(*d) && d.has_capability(DeviceCapability::Button))
                {
                    if let Some(button) = device.interface::<eis::Button>() {
                        let state = if event.state() == ButtonState::Pressed {
                            eis::button::ButtonState::Press
                        } else {
                            eis::button::ButtonState::Released
                        };
                        button.button(code, state);
                        device.frame(time);
                    }
                }
            }
            InputEvent::PointerAxis { event } => {
                if let Some(device) = live
                    .devices
                    .iter()
                    .find(|d| live.ready.contains(*d) && d.has_capability(DeviceCapability::Scroll))
                {
                    if let Some(scroll) = device.interface::<eis::Scroll>() {
                        let horizontal = event.amount(Axis::Horizontal).unwrap_or(0.0);
                        let vertical = event.amount(Axis::Vertical).unwrap_or(0.0);
                        if horizontal != 0.0 || vertical != 0.0 {
                            scroll.scroll(horizontal as f32, vertical as f32);
                        }
                        if event.source() == AxisSource::Wheel {
                            scroll.scroll_discrete(
                                event.amount_v120(Axis::Horizontal).unwrap_or(0.0) as i32,
                                event.amount_v120(Axis::Vertical).unwrap_or(0.0) as i32,
                            );
                        } else {
                            let (horizontal, vertical) = scroll_stop_axes(
                                event.source(),
                                event.amount(Axis::Horizontal),
                                event.amount(Axis::Vertical),
                            );
                            if horizontal || vertical {
                                scroll.scroll_stop(u32::from(horizontal), u32::from(vertical), 0);
                            }
                        }
                        device.frame(time);
                    }
                }
            }
            _ => return CaptureRoute::Local,
        }
        let flush_err = live
            .connection
            .as_ref()
            .and_then(|connection| flush_ei(connection).err());
        if let Some(e) = flush_err {
            tracing::warn!("input capture: flush failed during input: {e}");
            self.input_capture_disconnected(&active);
            return CaptureRoute::Local;
        }
        if let Some(modifiers) = modifiers {
            self.broadcast_input_capture_modifiers(modifiers);
        }
        CaptureRoute::Intercepted
    }

    fn update_input_capture_key<I: InputBackend>(
        &mut self,
        event: &I::KeyboardKeyEvent,
    ) -> Option<SerializedMods> {
        let keyboard = self.seat.get_keyboard()?;
        let local = keyboard.modifier_state();
        let capture = self
            .input_capture_connections
            .active
            .as_ref()
            .map(|active| active.modifiers)?;
        keyboard.set_modifier_state(capture);
        keyboard.input::<(), _>(
            self,
            event.key_code(),
            event.state(),
            SERIAL_COUNTER.next_serial(),
            event.time(),
            |_, _, _| FilterResult::Intercept(()),
        );
        let current = keyboard.modifier_state();
        keyboard.set_modifier_state(local);
        if let Some(active) = self.input_capture_connections.active.as_mut() {
            active.modifiers = current;
        }
        (current.serialized != capture.serialized).then_some(current.serialized)
    }

    /// Move the capture's modifier snapshot past a transition the local path
    /// made in the seat.
    ///
    /// The keys the capture consumes are replayed into the seat from that
    /// snapshot (`update_input_capture_key`), which is how it learns they came
    /// up as well as went down. A key the capture ignores is the local path's:
    /// it was already down when the capture began, so `process_input_event`
    /// delivers its release to the client that saw the press — and the
    /// snapshot has to follow it, or the peer keeps being told the modifier is
    /// held and `capture_allows_key` keeps matching chords written with it.
    fn adopt_local_modifier_transition(&mut self, before: ModifiersState) {
        let Some(keyboard) = self.seat.get_keyboard() else {
            return;
        };
        let local = keyboard.modifier_state();
        let Some(capture) = self
            .input_capture_connections
            .active
            .as_ref()
            .map(|active| active.modifiers)
        else {
            return;
        };
        let adopted = ModifiersState {
            // Only a modifier this delivery moved in the seat is the local
            // path's to take; the ones it did not touch are still the
            // capture's, and its key events keep moving them.
            ctrl: local_transition(capture.ctrl, before.ctrl, local.ctrl),
            alt: local_transition(capture.alt, before.alt, local.alt),
            shift: local_transition(capture.shift, before.shift, local.shift),
            caps_lock: local_transition(capture.caps_lock, before.caps_lock, local.caps_lock),
            logo: local_transition(capture.logo, before.logo, local.logo),
            num_lock: local_transition(capture.num_lock, before.num_lock, local.num_lock),
            iso_level3_shift: local_transition(
                capture.iso_level3_shift,
                before.iso_level3_shift,
                local.iso_level3_shift,
            ),
            iso_level5_shift: local_transition(
                capture.iso_level5_shift,
                before.iso_level5_shift,
                local.iso_level5_shift,
            ),
            ..capture
        };
        if adopted == capture {
            return;
        }
        // `serialized` is the form the peer is sent and the one the broadcast
        // compares against, and the keymap is what turns these modifiers back
        // into a mask: let the seat do the round trip, as the replayed capture
        // keys do, and put the local state back afterwards.
        let _ = keyboard.set_modifier_state(adopted);
        let adopted = keyboard.modifier_state();
        let _ = keyboard.set_modifier_state(local);
        if let Some(active) = self.input_capture_connections.active.as_mut() {
            active.modifiers = adopted;
        }
    }

    fn prime_input_capture_modifiers(&mut self, session: &OwnedObjectPath, device: &Device) {
        if !device.has_capability(DeviceCapability::Keyboard) {
            return;
        }
        let Some(keyboard) = self.seat.get_keyboard() else {
            return;
        };
        let modifiers = keyboard.modifier_state().serialized;
        let Some(live) = self.input_capture_connections.live.get(session) else {
            return;
        };
        if let Some(interface) = device.interface::<eis::Keyboard>() {
            send_keyboard_modifiers(live.connection.as_ref(), &interface, modifiers);
            if let Some(e) = live
                .connection
                .as_ref()
                .and_then(|connection| flush_ei(connection).err())
            {
                tracing::warn!("input capture: flush on modifier prime failed: {e}");
                self.input_capture_disconnected(session);
                return;
            }
        }
        self.input_capture_connections.modifiers = Some(modifiers);
    }

    fn sync_input_capture_modifiers(&mut self) {
        let modifiers = if let Some(active) = self.input_capture_connections.active.as_ref() {
            active.modifiers.serialized
        } else {
            let Some(keyboard) = self.seat.get_keyboard() else {
                return;
            };
            keyboard.modifier_state().serialized
        };
        self.broadcast_input_capture_modifiers(modifiers);
    }

    fn broadcast_input_capture_modifiers(&mut self, modifiers: SerializedMods) {
        if self.input_capture_connections.modifiers == Some(modifiers) {
            return;
        }
        self.input_capture_connections.modifiers = Some(modifiers);
        let mut disconnected = Vec::new();
        for (session, live) in &self.input_capture_connections.live {
            for device in live
                .ready
                .iter()
                .filter(|device| device.has_capability(DeviceCapability::Keyboard))
            {
                if let Some(interface) = device.interface::<eis::Keyboard>() {
                    send_keyboard_modifiers(live.connection.as_ref(), &interface, modifiers);
                }
            }
            if let Some(connection) = &live.connection {
                if let Err(e) = flush_ei(connection) {
                    tracing::warn!("input capture: flush on modifier sync failed: {e}");
                    disconnected.push(session.clone());
                }
            }
        }
        for session in disconnected {
            self.input_capture_disconnected(&session);
        }
    }
}

/// Flush the EI socket, distinguishing a peer that is behind from one that is
/// gone.
///
/// The socket reis builds from the portal's fd is non-blocking — `eis::Context::new`
/// sets `O_NONBLOCK` — and `flush` only hands the peer what its receive queue
/// can take: whatever it could not write stays in reis's buffer and goes out on
/// the next flush. So `WouldBlock`/`EAGAIN` means the client is not reading fast
/// enough, which a burst of captured motion produces routinely; it is not a
/// disconnect. Tearing the session down there ends a capture the client is
/// still using, and takes the queued events with it.
///
/// Every other error is left to the caller, which reports it and disconnects.
fn flush_ei(connection: &reis::request::Connection) -> io::Result<()> {
    match connection.flush() {
        Ok(()) => Ok(()),
        Err(err) => {
            let err = io::Error::from(err);
            if err.kind() == io::ErrorKind::WouldBlock {
                Ok(())
            } else {
                Err(err)
            }
        }
    }
}

fn send_keyboard_modifiers(
    connection: Option<&reis::request::Connection>,
    keyboard: &eis::Keyboard,
    modifiers: SerializedMods,
) {
    let Some(connection) = connection else { return };
    let (depressed, locked, latched, group) = modifier_args(modifiers);
    connection
        .with_next_serial(|serial| keyboard.modifiers(serial, depressed, locked, latched, group));
}

fn modifier_args(modifiers: SerializedMods) -> (u32, u32, u32, u32) {
    (
        modifiers.depressed,
        modifiers.locked,
        modifiers.latched,
        modifiers.layout_effective,
    )
}

/// A modifier the local delivery moved in the seat belongs to the local state
/// now; one it did not touch is still whatever the capture's snapshot holds.
fn local_transition(capture: bool, before: bool, after: bool) -> bool {
    if before == after {
        capture
    } else {
        after
    }
}

fn scroll_stop_axes(
    source: AxisSource,
    horizontal: Option<f64>,
    vertical: Option<f64>,
) -> (bool, bool) {
    (
        source == AxisSource::Finger && horizontal == Some(0.0),
        source == AxisSource::Finger && vertical == Some(0.0),
    )
}

fn session_generation_matches(session: &Session, generation: u64) -> bool {
    session.generation == generation
}

fn event_time_us<I: InputBackend>(event: &InputEvent<I>) -> u64 {
    match event {
        InputEvent::Keyboard { event } => event.time().micros(),
        InputEvent::PointerMotion { event } => event.time().micros(),
        InputEvent::PointerMotionAbsolute { event } => event.time().micros(),
        InputEvent::PointerButton { event } => event.time().micros(),
        InputEvent::PointerAxis { event } => event.time().micros(),
        _ => 0,
    }
}

fn crosses(barrier: Barrier, from: Point<f64, Logical>, to: Point<f64, Logical>) -> bool {
    if barrier.x1 == barrier.x2 {
        let x = f64::from(barrier.x1);
        (from.x - x) * (to.x - x) <= 0.0
            && from.x != to.x
            && between(
                intersection(from.y, to.y, from.x, to.x, x),
                barrier.y1,
                barrier.y2,
            )
    } else {
        let y = f64::from(barrier.y1);
        (from.y - y) * (to.y - y) <= 0.0
            && from.y != to.y
            && between(
                intersection(from.x, to.x, from.y, to.y, y),
                barrier.x1,
                barrier.x2,
            )
    }
}

fn intersection(a: f64, b: f64, from: f64, to: f64, line: f64) -> f64 {
    a + (b - a) * ((line - from) / (to - from))
}

fn between(value: f64, a: i32, b: i32) -> bool {
    value >= f64::from(a.min(b)) && value <= f64::from(a.max(b))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ViewportState;

    const ZONE: Zone = Zone {
        width: 100,
        height: 80,
        x: 10,
        y: 20,
    };

    #[test]
    fn barriers_must_be_non_diagonal_output_edges() {
        assert!(valid_barrier(
            Barrier {
                id: 1,
                x1: 110,
                y1: 20,
                x2: 110,
                y2: 100
            },
            &[ZONE]
        ));
        assert!(!valid_barrier(
            Barrier {
                id: 1,
                x1: 50,
                y1: 20,
                x2: 50,
                y2: 100
            },
            &[ZONE]
        ));

        let staggered = Zone {
            x: 110,
            y: 20,
            width: 100,
            height: 40,
        };
        assert!(valid_barrier(
            Barrier {
                id: 2,
                x1: 110,
                y1: 60,
                x2: 110,
                y2: 100,
            },
            &[ZONE, staggered],
        ));
        let adjacent = Zone { x: 110, ..ZONE };
        assert!(!valid_barrier(
            Barrier {
                id: 1,
                x1: 110,
                y1: 20,
                x2: 110,
                y2: 100,
            },
            &[ZONE, adjacent],
        ));
        assert!(!valid_barrier(
            Barrier {
                id: 1,
                x1: 10,
                y1: 20,
                x2: 110,
                y2: 100
            },
            &[ZONE]
        ));
    }

    #[test]
    fn crossing_requires_motion_through_segment() {
        let barrier = Barrier {
            id: 1,
            x1: 100,
            y1: 0,
            x2: 100,
            y2: 80,
        };
        assert!(crosses(barrier, (90.0, 40.0).into(), (110.0, 40.0).into()));
        assert!(!crosses(barrier, (90.0, 90.0).into(), (110.0, 90.0).into()));
    }

    #[test]
    fn stale_session_generations_do_not_match_reused_paths() {
        let path = OwnedObjectPath::try_from("/org/example/session").unwrap();
        let shared = Shared::default();
        let session = Session {
            generation: 7,
            app_id: "org.example.App".into(),
            started: true,
            capabilities: SUPPORTED_CAPABILITIES,
            enabled: true,
            eis: true,
            barriers: Vec::new(),
        };
        assert!(session_generation_matches(&session, 7));
        assert!(!session_generation_matches(&session, 6));
        shared
            .0
            .lock()
            .unwrap()
            .sessions
            .insert(path.clone(), session);
        shared.remove(&path, 6);
        assert!(shared.0.lock().unwrap().sessions.contains_key(&path));
        shared.remove(&path, 7);
        assert!(!shared.0.lock().unwrap().sessions.contains_key(&path));
    }

    fn session_path(n: usize) -> OwnedObjectPath {
        OwnedObjectPath::try_from(format!(
            "/org/freedesktop/portal/desktop/session/1_1/input{n}"
        ))
        .expect("a session path")
    }

    /// InputCapture shares the portal session table with ScreenCast and
    /// RemoteDesktop, so its CreateSession/CreateSession2 must be held to the
    /// same total ceiling: a fresh handle past MAX_SESSIONS is refused and
    /// leaves the table unchanged, while replacing an existing handle still
    /// fits at the ceiling and freeing a slot admits the next one. Mirrors
    /// `screencast/portal.rs`'s `the_session_table_has_a_ceiling`.
    #[test]
    fn the_input_capture_session_table_has_a_ceiling() {
        let mut frontend = crate::screencast::portal::Frontend::default();
        for n in 0..MAX_SESSIONS {
            // Mix in rows not created by InputCapture: the cap is over the
            // whole table, not just one interface's entries.
            let session = if n % 3 == 1 {
                crate::screencast::portal::Session::new_input_capture("app", None, n as u64 + 1)
            } else {
                crate::screencast::portal::Session::default()
            };
            insert_portal_session(&mut frontend, session_path(n), session)
                .expect("a row below the ceiling");
        }
        assert_eq!(frontend.sessions.len(), MAX_SESSIONS);
        assert!(
            insert_portal_session(
                &mut frontend,
                session_path(MAX_SESSIONS),
                crate::screencast::portal::Session::new_input_capture("app", None, 99),
            )
            .is_none(),
            "a fresh input-capture handle past the ceiling is refused"
        );
        assert_eq!(
            frontend.sessions.len(),
            MAX_SESSIONS,
            "and the refusal leaves the table unchanged"
        );

        // Replacing an existing handle does not grow the table, so it fits at
        // the ceiling: the displaced row is returned for release.
        let existing = session_path(0);
        let replaced = insert_portal_session(
            &mut frontend,
            existing.clone(),
            crate::screencast::portal::Session::new_input_capture("other", None, 100),
        )
        .expect("a replacement fits at the ceiling");
        assert!(replaced.is_some());
        assert_eq!(frontend.sessions.len(), MAX_SESSIONS);

        // Close (or any removal) frees a slot for the next new handle.
        frontend.sessions.remove(&existing);
        let displaced = insert_portal_session(
            &mut frontend,
            session_path(MAX_SESSIONS),
            crate::screencast::portal::Session::new_input_capture("app", None, 101),
        )
        .expect("a slot freed by a closed session is reusable");
        assert!(displaced.is_none());
        assert_eq!(frontend.sessions.len(), MAX_SESSIONS);
    }

    /// A failed or cancelled combined CreateSession must remove the rows it
    /// created, and only those: a cleanup carrying an old generation must not
    /// delete a newer session that reused the path meanwhile.
    #[test]
    fn a_failed_start_cleans_up_only_its_own_rows() {
        let (sender, _channel) = smithay::reexports::calloop::channel::channel();
        let sessions: crate::screencast::portal::Sessions = Default::default();
        let shared = Shared::default();
        let capture = InputCapture::new(sender, sessions.clone(), shared.clone());
        let path = session_path(0);
        let input = |generation: u64| Session {
            generation,
            app_id: "org.example.App".into(),
            started: false,
            capabilities: 0,
            enabled: false,
            eis: false,
            barriers: Vec::new(),
        };
        shared
            .0
            .lock()
            .unwrap()
            .sessions
            .insert(path.clone(), input(5));
        sessions.lock().unwrap().sessions.insert(
            path.clone(),
            crate::screencast::portal::Session::new_input_capture("org.example.App", None, 5),
        );

        assert!(
            !capture.forget_rows(&path, 4),
            "a cleanup with a stale generation removes nothing"
        );
        assert!(shared.0.lock().unwrap().sessions.contains_key(&path));
        assert!(sessions.lock().unwrap().sessions.contains_key(&path));

        assert!(
            capture.forget_rows(&path, 5),
            "the failed session's generation is removed from both tables"
        );
        assert!(shared.0.lock().unwrap().sessions.is_empty());
        assert!(sessions.lock().unwrap().sessions.is_empty());

        // A row created meanwhile at the same path is not the failed
        // session's to remove.
        shared
            .0
            .lock()
            .unwrap()
            .sessions
            .insert(path.clone(), input(6));
        sessions.lock().unwrap().sessions.insert(
            path.clone(),
            crate::screencast::portal::Session::new_input_capture("org.example.App", None, 6),
        );
        assert!(!capture.forget_rows(&path, 5));
        assert!(shared.0.lock().unwrap().sessions.contains_key(&path));
        assert!(sessions.lock().unwrap().sessions.contains_key(&path));
    }

    /// The two source-level obligations the helper tests cannot observe
    /// without a live zbus ObjectServer: `create` goes through the capped
    /// insert, and the combined CreateSession cleans a failed/cancelled start
    /// back off instead of leaving rows behind.
    #[test]
    fn input_capture_create_uses_the_capped_table_and_cleans_up_failed_starts() {
        let source = include_str!("input_capture.rs");
        let source = source.split("#[cfg(test)]").next().unwrap_or(source);
        assert!(
            source.contains("match insert_portal_session("),
            "InputCapture::create must insert through the capped helper"
        );
        assert!(
            source.contains("if response != RESPONSE_SUCCESS {")
                && source.contains("self.forget_created(&path, generation, server).await;"),
            "a failed or cancelled CreateSession must take its session row back off"
        );
    }

    #[test]
    fn keyboard_modifier_arguments_use_ei_order() {
        assert_eq!(
            modifier_args(SerializedMods {
                depressed: 1,
                latched: 2,
                locked: 4,
                layout_effective: 8,
            }),
            (1, 4, 2, 8)
        );
    }

    #[test]
    fn allowed_capture_keys_and_buttons_are_tracked_until_release() {
        let mut active = Active {
            session: OwnedObjectPath::try_from("/org/freedesktop/portal/desktop/session/1")
                .unwrap(),
            generation: 1,
            id: 1,
            ignored_keys: HashSet::new(),
            ignored_buttons: HashSet::new(),
            allowed_keys: HashSet::new(),
            allowed_buttons: HashSet::new(),
            captured_keys: HashSet::new(),
            captured_buttons: HashSet::new(),
            last_absolute: None,
            modifiers: ModifiersState {
                logo: true,
                ..Default::default()
            },
        };
        let bindings = vec![
            crate::binding::parse("allow_input_capture+Mod4+q=close").unwrap(),
            crate::binding::parse("allow_input_capture+Mod4+Mouse1=shell overview").unwrap(),
        ];
        // Active capture modifiers match the chord even when pre-capture local
        // modifiers are empty.
        assert!(crate::binding::find_binding(
            &bindings,
            &active.modifiers,
            smithay::input::keyboard::keysyms::KEY_q,
            "",
            false,
            false,
            None,
        )
        .is_some_and(|bound| bound.allow_input_capture));
        assert!(crate::binding::find_button(
            &bindings,
            &active.modifiers,
            0x110,
            "",
            false,
            false,
            None,
        )
        .is_some_and(|bound| bound.allow_input_capture));

        active.note_allowed_key(16);
        assert!(active.take_allowed_key(16));
        assert!(!active.take_allowed_key(16));

        active.note_allowed_button(0x110);
        assert!(active.take_allowed_button(0x110));
        assert!(!active.take_allowed_button(0x110));
    }

    /// The keycodes evdev gives the modifiers, minus the eight the X11
    /// numbering adds — the form the capture bookkeeping keeps.
    const LEFT_CTRL: u32 = 29;
    const RIGHT_CTRL: u32 = 97;
    const LEFT_ALT: u32 = 56;
    const RIGHT_ALT: u32 = 100;
    const ESCAPE: u32 = 1;
    /// Caps Lock, the one modifier that stays in the seat once its key is up
    /// — releasing it cannot undo the toggle a capture made.
    const CAPS_LOCK: u32 = 58;
    /// Super: a modifier `release_held_keys` lets go of when a lock ends the
    /// capture.
    const SUPER: u32 = 125;
    /// The key every `allow_input_capture` test chord ends on.
    const Q: u32 = 16;
    /// The left mouse button, as `input-event-codes.h` numbers it.
    const BTN_LEFT: u32 = 0x110;

    /// A key event from a backend the tests invent: the real ones wrap FFI
    /// handles nobody can fabricate, and everything under test reads only the
    /// keycode and the state.
    struct FakeKey {
        keycode: u32,
        state: KeyState,
    }

    impl Event<FakeBackend> for FakeKey {
        fn time(&self) -> smithay::backend::input::InputTime {
            smithay::backend::input::InputTime::now()
        }

        fn device(&self) -> FakeDevice {
            FakeDevice
        }
    }

    impl KeyboardKeyEvent<FakeBackend> for FakeKey {
        fn key_code(&self) -> smithay::input::keyboard::Keycode {
            smithay::input::keyboard::Keycode::new(self.keycode)
        }

        fn state(&self) -> KeyState {
            self.state
        }

        fn count(&self) -> u32 {
            1
        }
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
    struct FakeDevice;

    /// The button twin of `FakeKey`: nothing under test reads more than the
    /// button code and the state.
    struct FakeButton {
        button: u32,
        state: ButtonState,
    }

    impl Event<FakeBackend> for FakeButton {
        fn time(&self) -> smithay::backend::input::InputTime {
            smithay::backend::input::InputTime::now()
        }

        fn device(&self) -> FakeDevice {
            FakeDevice
        }
    }

    impl smithay::backend::input::PointerButtonEvent<FakeBackend> for FakeButton {
        fn button_code(&self) -> u32 {
            self.button
        }

        fn state(&self) -> ButtonState {
            self.state
        }
    }

    /// An absolute pointer event — a touchscreen or tablet in absolute mode —
    /// reporting the fraction of the glass it is pointing at, which is what the
    /// compositor scales against the layout.
    struct FakeAbsolute {
        x: f64,
        y: f64,
    }

    impl Event<FakeBackend> for FakeAbsolute {
        fn time(&self) -> smithay::backend::input::InputTime {
            smithay::backend::input::InputTime::now()
        }

        fn device(&self) -> FakeDevice {
            FakeDevice
        }
    }

    impl smithay::backend::input::AbsolutePositionEvent<FakeBackend> for FakeAbsolute {
        fn x(&self) -> f64 {
            self.x
        }

        fn y(&self) -> f64 {
            self.y
        }

        fn x_transformed(&self, width: i32) -> f64 {
            self.x * f64::from(width)
        }

        fn y_transformed(&self, height: i32) -> f64 {
            self.y * f64::from(height)
        }
    }

    impl smithay::backend::input::PointerMotionAbsoluteEvent<FakeBackend> for FakeAbsolute {}

    impl smithay::backend::input::Device for FakeDevice {
        fn id(&self) -> String {
            "fake".into()
        }

        fn name(&self) -> String {
            "fake".into()
        }

        fn has_capability(&self, _capability: smithay::backend::input::DeviceCapability) -> bool {
            true
        }

        fn usb_id(&self) -> Option<(u32, u32)> {
            None
        }

        fn syspath(&self) -> Option<std::path::PathBuf> {
            None
        }
    }

    struct FakeBackend;

    impl InputBackend for FakeBackend {
        type Device = FakeDevice;
        type KeyboardKeyEvent = FakeKey;
        type PointerAxisEvent = smithay::backend::input::UnusedEvent;
        type PointerButtonEvent = FakeButton;
        type PointerMotionEvent = smithay::backend::input::UnusedEvent;
        type PointerMotionAbsoluteEvent = FakeAbsolute;
        type GestureSwipeBeginEvent = smithay::backend::input::UnusedEvent;
        type GestureSwipeUpdateEvent = smithay::backend::input::UnusedEvent;
        type GestureSwipeEndEvent = smithay::backend::input::UnusedEvent;
        type GesturePinchBeginEvent = smithay::backend::input::UnusedEvent;
        type GesturePinchUpdateEvent = smithay::backend::input::UnusedEvent;
        type GesturePinchEndEvent = smithay::backend::input::UnusedEvent;
        type GestureHoldBeginEvent = smithay::backend::input::UnusedEvent;
        type GestureHoldEndEvent = smithay::backend::input::UnusedEvent;
        type TouchDownEvent = smithay::backend::input::UnusedEvent;
        type TouchUpEvent = smithay::backend::input::UnusedEvent;
        type TouchMotionEvent = smithay::backend::input::UnusedEvent;
        type TouchCancelEvent = smithay::backend::input::UnusedEvent;
        type TouchFrameEvent = smithay::backend::input::UnusedEvent;
        type TabletToolAxisEvent = smithay::backend::input::UnusedEvent;
        type TabletToolProximityEvent = smithay::backend::input::UnusedEvent;
        type TabletToolTipEvent = smithay::backend::input::UnusedEvent;
        type TabletToolButtonEvent = smithay::backend::input::UnusedEvent;
        type TabletPadButtonEvent = smithay::backend::input::UnusedEvent;
        type TabletPadRingEvent = smithay::backend::input::UnusedEvent;
        type TabletPadStripEvent = smithay::backend::input::UnusedEvent;
        type SwitchToggleEvent = smithay::backend::input::UnusedEvent;
        type SpecialEvent = smithay::backend::input::UnusedEvent;
    }

    fn test_state() -> ViewportState {
        let mut event_loop =
            smithay::reexports::calloop::EventLoop::<ViewportState>::try_new().expect("event loop");
        let display =
            smithay::reexports::wayland_server::Display::<ViewportState>::new().expect("display");
        ViewportState::new(&mut event_loop, display, None, false).expect("state")
    }

    fn test_session() -> OwnedObjectPath {
        OwnedObjectPath::try_from("/org/freedesktop/portal/desktop/session/1").expect("path")
    }

    /// A state with the event loop that owns its sources kept alive beside it,
    /// for the tests that have to dispatch (the EI ones: the peer's requests
    /// only reach the compositor through it).
    fn dispatchable_state() -> (
        smithay::reexports::calloop::EventLoop<'static, ViewportState>,
        ViewportState,
    ) {
        let mut event_loop =
            smithay::reexports::calloop::EventLoop::<ViewportState>::try_new().expect("event loop");
        let display =
            smithay::reexports::wayland_server::Display::<ViewportState>::new().expect("display");
        let state = ViewportState::new(&mut event_loop, display, None, false).expect("state");
        (event_loop, state)
    }

    /// Records what the other end of an input-capture connection is sent.
    type PeerEvents = Arc<Mutex<Vec<reis::event::EiEvent>>>;

    /// The peer of an input-capture session, as the portal hands it one: a
    /// receiver-context EI client that binds every capability and
    /// acknowledges every device, collecting what Viewport sends until the
    /// socket closes.
    fn ei_peer(
        stream: std::os::unix::net::UnixStream,
        received: PeerEvents,
    ) -> std::thread::JoinHandle<()> {
        std::thread::spawn(move || {
            let Ok(context) = reis::ei::Context::new(stream) else {
                return;
            };
            let Ok((_connection, events)) = context.handshake_blocking(
                "viewport-input-capture-test",
                reis::ei::handshake::ContextType::Receiver,
            ) else {
                return;
            };
            for event in events {
                let Ok(event) = event else { break };
                match &event {
                    reis::event::EiEvent::SeatAdded(added) => added.seat.bind_capabilities(
                        DeviceCapability::Keyboard
                            | DeviceCapability::Pointer
                            | DeviceCapability::Button,
                    ),
                    reis::event::EiEvent::DeviceAdded(added) => added.device.device().ready(),
                    _ => {}
                }
                let _ = context.flush();
                received.lock().unwrap().push(event);
            }
        })
    }

    /// A live input-capture session whose EI peer has bound and acknowledged
    /// its devices, with the event loop that carries the peer's requests and
    /// everything the peer was sent. `barriers` are the glass edges the
    /// session's capture activates on.
    fn peer_capture(
        barriers: Vec<Barrier>,
    ) -> (
        smithay::reexports::calloop::EventLoop<'static, ViewportState>,
        ViewportState,
        PeerEvents,
        std::thread::JoinHandle<()>,
        OwnedObjectPath,
    ) {
        let (peer_stream, our_stream) = std::os::unix::net::UnixStream::pair().expect("socketpair");
        let received: PeerEvents = Arc::new(Mutex::new(Vec::new()));
        let peer = ei_peer(peer_stream, Arc::clone(&received));

        let (mut event_loop, mut state) = dispatchable_state();
        let session = test_session();
        portal_session(&mut state, &session, barriers);
        state.connect_input_capture_eis(session.clone(), 1, our_stream, SUPPORTED_CAPABILITIES);

        // Nothing can be captured until the peer has bound its devices and
        // acknowledged them; that conversation only moves on dispatch.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        while state
            .input_capture_connections
            .live
            .get(&session)
            .is_none_or(|live| live.ready.len() < 2)
        {
            assert!(
                std::time::Instant::now() < deadline,
                "the peer never bound its devices"
            );
            event_loop
                .dispatch(std::time::Duration::from_millis(20), &mut state)
                .expect("dispatch");
        }
        (event_loop, state, received, peer, session)
    }

    fn capture(session: &OwnedObjectPath) -> Active {
        Active {
            session: session.clone(),
            generation: 1,
            id: 1,
            ignored_keys: HashSet::new(),
            ignored_buttons: HashSet::new(),
            allowed_keys: HashSet::new(),
            allowed_buttons: HashSet::new(),
            captured_keys: HashSet::new(),
            captured_buttons: HashSet::new(),
            last_absolute: None,
            modifiers: ModifiersState::default(),
        }
    }

    fn key_event(code: u32, state: KeyState) -> InputEvent<FakeBackend> {
        InputEvent::Keyboard {
            event: FakeKey {
                keycode: code + 8,
                state,
            },
        }
    }

    fn button_event(button: u32, state: ButtonState) -> InputEvent<FakeBackend> {
        InputEvent::PointerButton {
            event: FakeButton { button, state },
        }
    }

    /// An absolute pointer event: the fraction of the glass a touchscreen or
    /// absolute-mode tablet names.
    fn absolute_event(x: f64, y: f64) -> InputEvent<FakeBackend> {
        InputEvent::PointerMotionAbsolute {
            event: FakeAbsolute { x, y },
        }
    }

    /// A portal session the compositor knows about, enabled and served over
    /// EI, so the input path offers it the desk. `barriers` are the glass edges
    /// that activate it.
    fn portal_session(
        state: &mut ViewportState,
        session: &OwnedObjectPath,
        barriers: Vec<Barrier>,
    ) {
        crate::dbus_util::lock_unpoisoned(&state.input_capture_shared.0)
            .sessions
            .insert(
                session.clone(),
                Session {
                    generation: 1,
                    app_id: "org.example.App".into(),
                    started: true,
                    capabilities: SUPPORTED_CAPABILITIES,
                    enabled: true,
                    eis: true,
                    barriers,
                },
            );
    }

    /// Feeds a key into the seat the way a consumed capture event does: with
    /// the capture's modifier snapshot in front of the seat's local state.
    fn capture_key(state: &mut ViewportState, code: u32, key_state: KeyState) {
        let _ = state.update_input_capture_key::<FakeBackend>(&FakeKey {
            keycode: code + 8,
            state: key_state,
        });
    }

    /// Both hands' Ctrl and Alt arm the escape chord. A right-hand Ctrl that
    /// did not latch would restrict the chord to half the keyboard.
    #[test]
    fn either_hand_arms_the_escape_chord() {
        let mut state = test_state();
        state.input_capture_connections.active = Some(capture(&test_session()));

        for code in [LEFT_CTRL, RIGHT_CTRL] {
            let _ = state.intercept_input_capture(&key_event(code, KeyState::Pressed));
            assert!(state.input_capture_connections.ctrl, "Ctrl armed by {code}");
            let _ = state.intercept_input_capture(&key_event(code, KeyState::Released));
            assert!(
                !state.input_capture_connections.ctrl,
                "Ctrl released by {code}"
            );
        }
        for code in [LEFT_ALT, RIGHT_ALT] {
            let _ = state.intercept_input_capture(&key_event(code, KeyState::Pressed));
            assert!(state.input_capture_connections.alt, "Alt armed by {code}");
            let _ = state.intercept_input_capture(&key_event(code, KeyState::Released));
            assert!(
                !state.input_capture_connections.alt,
                "Alt released by {code}"
            );
        }
    }

    /// Ctrl and Alt are each two keycodes on a keyboard, and the chord asks
    /// whether the modifier is held — not whether the *last* transition of
    /// either keycode was a release. One bool per modifier was cleared by the
    /// release of either side, so letting go of the right-hand Ctrl while the
    /// left was still down disarmed the emergency chord.
    #[test]
    fn releasing_one_side_of_a_modifier_keeps_the_chord_armed() {
        let mut state = test_state();
        state.input_capture_connections.active = Some(capture(&test_session()));
        for code in [LEFT_CTRL, RIGHT_CTRL, LEFT_ALT] {
            let _ = state.intercept_input_capture(&key_event(code, KeyState::Pressed));
        }

        let _ = state.intercept_input_capture(&key_event(RIGHT_CTRL, KeyState::Released));
        assert!(
            state.input_capture_connections.ctrl,
            "the left-hand Ctrl is still holding the chord armed"
        );
        assert_eq!(
            state.intercept_input_capture(&key_event(ESCAPE, KeyState::Pressed)),
            CaptureRoute::Intercepted,
            "the chord still fires"
        );
        assert!(state.input_capture_connections.active.is_none());
    }

    /// The chord releases a capture, so with none to release it is the focused
    /// client's like any other chord. Read off the modifier flags alone — which
    /// are maintained whether or not a session is up — every
    /// `Ctrl+Alt+Escape` typed at a desk with no capture was swallowed, and
    /// every enabled session was suspended with it.
    #[test]
    fn the_escape_chord_is_the_clients_without_a_capture() {
        let mut state = test_state();
        let session = test_session();
        portal_session(&mut state, &session, Vec::new());
        for code in [LEFT_CTRL, LEFT_ALT] {
            assert_eq!(
                state.intercept_input_capture(&key_event(code, KeyState::Pressed)),
                CaptureRoute::Local,
                "no capture is active"
            );
        }

        assert_eq!(
            state.intercept_input_capture(&key_event(ESCAPE, KeyState::Pressed)),
            CaptureRoute::Local,
            "with no capture to release, the Escape belongs to the focused client"
        );
        assert!(
            crate::dbus_util::lock_unpoisoned(&state.input_capture_shared.0)
                .sessions
                .get(&session)
                .is_some_and(|entry| entry.enabled),
            "the session was left running"
        );
    }

    /// A modifier the capture is still holding when the session stops: the
    /// seat has to let go of it and the physical release that follows must be
    /// the capture's to swallow, exactly once.
    #[test]
    fn a_held_modifier_is_released_when_the_session_stops() {
        let mut state = test_state();
        state.input_capture_connections.active = Some(capture(&test_session()));
        state.input_capture_connections.ctrl = true;
        capture_key(&mut state, LEFT_CTRL, KeyState::Pressed);
        state
            .input_capture_connections
            .active
            .as_mut()
            .expect("active")
            .captured_keys
            .insert(LEFT_CTRL);
        assert!(
            state
                .input_capture_connections
                .active
                .as_ref()
                .expect("active")
                .modifiers
                .ctrl,
            "the capture is holding Ctrl"
        );

        state.deactivate_input_capture();

        assert!(state.input_capture_connections.active.is_none());
        assert!(state.input_capture_connections.modifiers.is_none());
        assert!(
            !state.input_capture_connections.ctrl,
            "the chord flag does not outlive the capture it was set in"
        );
        assert!(
            state
                .input_capture_connections
                .suppressed_keys
                .contains(&LEFT_CTRL),
            "the physical release that follows belongs to the capture"
        );

        // One release closes the record and leaves the seat with nothing held.
        assert_eq!(
            state.intercept_input_capture(&key_event(LEFT_CTRL, KeyState::Released)),
            CaptureRoute::Intercepted
        );
        assert!(!state
            .input_capture_connections
            .suppressed_keys
            .contains(&LEFT_CTRL));
        assert!(
            !state
                .seat
                .get_keyboard()
                .expect("keyboard")
                .modifier_state()
                .ctrl,
            "no modifier is left down in the seat"
        );
        // A duplicate release has nothing left to swallow and must not touch
        // the seat a second time.
        assert_eq!(
            state.intercept_input_capture(&key_event(LEFT_CTRL, KeyState::Released)),
            CaptureRoute::Local
        );
    }

    /// A modifier that was already down when capture began lives in the seat,
    /// not in the capture's snapshot: its press went to a local client before
    /// the session started. The release during capture must reach that client
    /// — and must not be consumed into the seat as an intercepted transition,
    /// which is what left the seat's own modifier state stuck down.
    #[test]
    fn a_key_held_across_activation_comes_back_up_locally() {
        let mut state = test_state();
        let keyboard = state.seat.get_keyboard().expect("keyboard");

        keyboard.input::<(), _>(
            &mut state,
            smithay::input::keyboard::Keycode::new(LEFT_CTRL + 8),
            KeyState::Pressed,
            SERIAL_COUNTER.next_serial(),
            smithay::backend::input::InputTime::now(),
            |_, _, _| FilterResult::Forward,
        );
        assert!(
            keyboard.modifier_state().ctrl,
            "Ctrl is down before capture"
        );

        // Activation copies the physically-down keys into `ignored_keys` and
        // primes the snapshot from the seat.
        state.input_capture_connections.down_keys.insert(LEFT_CTRL);
        state.input_capture_connections.ctrl = true;
        state.input_capture_connections.active = Some(Active {
            ignored_keys: HashSet::from([LEFT_CTRL]),
            modifiers: keyboard.modifier_state(),
            ..capture(&test_session())
        });

        state.process_local_input_event(key_event(LEFT_CTRL, KeyState::Released));

        assert!(
            !keyboard.modifier_state().ctrl,
            "the seat follows the release the local client was given"
        );
        assert!(
            !state.input_capture_connections.ctrl,
            "the chord flag follows it up as well"
        );
        assert!(
            !state
                .input_capture_connections
                .suppressed_keys
                .contains(&LEFT_CTRL),
            "a pre-capture release is not the capture's to swallow"
        );
    }

    /// A modifier the capture toggled belongs to the capture, not the desk. A
    /// binding that ends the capture from inside the event — `lock` runs
    /// `lock_with_shell`, which suspends it synchronously — must still put the
    /// local snapshot back. The teardown releases the keys the capture held,
    /// but a lock bit is not undone by releasing its key, so without the
    /// restore the seat keeps the capture's Caps Lock into the lock screen and
    /// everything after it.
    #[test]
    fn a_lock_binding_ending_capture_restores_the_local_modifiers() {
        let mut state = test_state();
        let keyboard = state.seat.get_keyboard().expect("keyboard");
        for key_state in [KeyState::Pressed, KeyState::Released] {
            keyboard.input::<(), _>(
                &mut state,
                smithay::input::keyboard::Keycode::new(CAPS_LOCK + 8),
                key_state,
                SERIAL_COUNTER.next_serial(),
                smithay::backend::input::InputTime::now(),
                |_, _, _| FilterResult::Forward,
            );
        }
        let local = keyboard.modifier_state();
        assert!(local.caps_lock, "Caps Lock is on before the capture");

        state.input_capture_connections.active = Some(Active {
            modifiers: local,
            ..capture(&test_session())
        });
        // The capture takes a Caps Lock press, so its mask holds the toggle
        // off while the seat's local state is restored to on after each of
        // them.
        capture_key(&mut state, CAPS_LOCK, KeyState::Pressed);
        capture_key(&mut state, CAPS_LOCK, KeyState::Released);
        assert!(
            !state
                .input_capture_connections
                .active
                .as_ref()
                .expect("active")
                .modifiers
                .caps_lock,
            "the capture holds Caps Lock off"
        );
        assert!(
            keyboard.modifier_state().caps_lock,
            "and the seat still has it on"
        );

        state.bindings =
            vec![crate::binding::parse("allow_input_capture+q=lock").expect("binding")];
        state.process_local_input_event(key_event(Q, KeyState::Pressed));

        assert!(state.locked, "the allowed binding locked the session");
        assert!(
            state.input_capture_connections.active.is_none(),
            "and the lock ended the capture"
        );
        assert!(
            keyboard.modifier_state().caps_lock,
            "the local snapshot comes back, not the capture's mask"
        );
    }

    /// The restore is not conditional on the capture surviving: an allowed
    /// binding that leaves the session running still has to hand the seat's
    /// local state back, or the next local keystroke carries the capture's
    /// modifiers.
    #[test]
    fn an_allowed_binding_that_keeps_capture_restores_the_local_modifiers() {
        let mut state = test_state();
        let keyboard = state.seat.get_keyboard().expect("keyboard");
        for key_state in [KeyState::Pressed, KeyState::Released] {
            keyboard.input::<(), _>(
                &mut state,
                smithay::input::keyboard::Keycode::new(CAPS_LOCK + 8),
                key_state,
                SERIAL_COUNTER.next_serial(),
                smithay::backend::input::InputTime::now(),
                |_, _, _| FilterResult::Forward,
            );
        }
        let local = keyboard.modifier_state();
        state.input_capture_connections.active = Some(Active {
            modifiers: local,
            ..capture(&test_session())
        });
        capture_key(&mut state, CAPS_LOCK, KeyState::Pressed);
        capture_key(&mut state, CAPS_LOCK, KeyState::Released);
        state.bindings =
            vec![crate::binding::parse("allow_input_capture+q=close").expect("binding")];

        state.process_local_input_event(key_event(Q, KeyState::Pressed));

        assert!(
            state.input_capture_connections.active.is_some(),
            "the capture survives the binding it allowed"
        );
        assert!(
            keyboard.modifier_state().caps_lock,
            "and the seat is back to the local state, not the capture's mask"
        );
    }

    /// The other half of the same teardown: a modifier the lock lets go of is
    /// not brought back by the restore. The snapshot was taken with Super down
    /// before the capture began, and `release_held_keys` releases every key the
    /// seat is holding before the capture is suspended. Putting the snapshot
    /// back whole would leave Super depressed with no key behind it — its
    /// physical release is absorbed, so it would stay down for good.
    #[test]
    fn a_lock_binding_does_not_revive_a_modifier_it_let_go_of() {
        let mut state = test_state();
        let keyboard = state.seat.get_keyboard().expect("keyboard");
        keyboard.input::<(), _>(
            &mut state,
            smithay::input::keyboard::Keycode::new(SUPER + 8),
            KeyState::Pressed,
            SERIAL_COUNTER.next_serial(),
            smithay::backend::input::InputTime::now(),
            |_, _, _| FilterResult::Forward,
        );
        let local = keyboard.modifier_state();
        assert!(local.logo, "Super is down before the capture");

        state.input_capture_connections.active = Some(Active {
            modifiers: local,
            ..capture(&test_session())
        });
        state.bindings =
            vec![crate::binding::parse("allow_input_capture+Mod4+q=lock").expect("binding")];
        state.process_local_input_event(key_event(Q, KeyState::Pressed));

        assert!(state.locked, "the allowed binding locked the session");
        assert!(
            state.input_capture_connections.active.is_none(),
            "and the lock ended the capture"
        );
        assert!(
            !keyboard.modifier_state().logo,
            "the lock let go of Super, and the seat stays that way"
        );
    }

    /// What the capture's snapshot holds is what the EI peer is told. A key
    /// that came back up locally has to leave that snapshot as well: it was
    /// still in it from the activation copy, so `sync_input_capture_modifiers`
    /// kept broadcasting the modifier as held and `capture_allows_key` kept
    /// matching chords written with a key the user had let go.
    #[test]
    fn a_local_release_clears_the_capture_modifier_snapshot() {
        let mut state = test_state();
        let keyboard = state.seat.get_keyboard().expect("keyboard");
        keyboard.input::<(), _>(
            &mut state,
            smithay::input::keyboard::Keycode::new(LEFT_CTRL + 8),
            KeyState::Pressed,
            SERIAL_COUNTER.next_serial(),
            smithay::backend::input::InputTime::now(),
            |_, _, _| FilterResult::Forward,
        );

        state.input_capture_connections.down_keys.insert(LEFT_CTRL);
        state.input_capture_connections.ctrl = true;
        state.input_capture_connections.active = Some(Active {
            ignored_keys: HashSet::from([LEFT_CTRL]),
            modifiers: keyboard.modifier_state(),
            ..capture(&test_session())
        });
        assert!(
            state
                .input_capture_connections
                .active
                .as_ref()
                .expect("active")
                .modifiers
                .ctrl,
            "the activation copy holds the pre-capture modifier"
        );

        state.process_local_input_event(key_event(LEFT_CTRL, KeyState::Released));

        let snapshot = state
            .input_capture_connections
            .active
            .as_ref()
            .expect("the release does not end the capture")
            .modifiers;
        assert!(
            !snapshot.ctrl,
            "the snapshot follows the release the local client was given"
        );
        assert_eq!(
            state.input_capture_connections.modifiers,
            Some(snapshot.serialized),
            "the peer is sent the state the release left behind"
        );
        assert_eq!(
            snapshot.serialized.depressed, 0,
            "no modifier is left for the peer to hold"
        );
    }

    /// Ctrl+Alt+Escape suspends the capture it is typed into. Neither flag may
    /// survive it: with both latched, the next lone Escape is read as the
    /// chord, swallowed, and every session suspended with no modifier held.
    #[test]
    fn the_escape_chord_clears_both_modifier_flags() {
        let mut state = test_state();
        state.input_capture_connections.active = Some(capture(&test_session()));
        for code in [LEFT_CTRL, LEFT_ALT] {
            let _ = state.intercept_input_capture(&key_event(code, KeyState::Pressed));
        }
        assert!(state.input_capture_connections.ctrl && state.input_capture_connections.alt);

        assert_eq!(
            state.intercept_input_capture(&key_event(ESCAPE, KeyState::Pressed)),
            CaptureRoute::Intercepted
        );
        assert!(
            state.input_capture_connections.active.is_none(),
            "the chord suspended the session"
        );
        assert!(
            !state.input_capture_connections.ctrl && !state.input_capture_connections.alt,
            "no modifier stays latched for the chord to fire on its own"
        );

        // The physical releases of the two modifiers arrive after the stop and
        // must close the records `deactivate` opened, without the flags
        // coming back.
        for code in [LEFT_CTRL, LEFT_ALT] {
            let _ = state.intercept_input_capture(&key_event(code, KeyState::Released));
        }
        assert!(!state.input_capture_connections.ctrl && !state.input_capture_connections.alt);

        // And a lone Escape is the focused client's again, not a chord.
        assert_eq!(
            state.intercept_input_capture(&key_event(ESCAPE, KeyState::Pressed)),
            CaptureRoute::Local
        );
    }

    /// A lock screen ends the capture without going through the unlocked
    /// path, so the chord flags have to be kept there too: Ctrl and Alt held
    /// and let go under the lock stayed latched, and the first Escape after
    /// unlocking re-fired the chord with no modifier down.
    #[test]
    fn locking_does_not_latch_the_chord_flags() {
        let mut state = test_state();
        state.input_capture_connections.active = Some(capture(&test_session()));
        for code in [LEFT_CTRL, LEFT_ALT] {
            let _ = state.intercept_input_capture(&key_event(code, KeyState::Pressed));
        }
        assert!(state.input_capture_connections.ctrl && state.input_capture_connections.alt);

        state.locked = true;
        for code in [LEFT_CTRL, LEFT_ALT] {
            assert_eq!(
                state.intercept_input_capture(&key_event(code, KeyState::Released)),
                CaptureRoute::Local,
                "a locked screen takes the release itself"
            );
        }
        assert!(
            !state.input_capture_connections.ctrl && !state.input_capture_connections.alt,
            "the releases reach the flags through the locked path"
        );

        state.locked = false;
        assert_eq!(
            state.intercept_input_capture(&key_event(ESCAPE, KeyState::Pressed)),
            CaptureRoute::Local,
            "a lone Escape after unlocking is the client's again"
        );
    }

    /// `down_keys`/`down_buttons` are the physical state `activate` copies into
    /// `ignored_keys`/`ignored_buttons`, so a release that arrives under the
    /// lock has to close its record there too: left behind, the next activation
    /// reads the key as held across the boundary and routes the release of its
    /// captured press Local — EIS keeps the key down while the local client is
    /// handed a release it never saw pressed.
    #[test]
    fn the_locked_path_keeps_the_physically_down_sets_honest() {
        const KEY_A: u32 = 30;
        const BUTTON_LEFT: u32 = 0x110;
        let mut state = test_state();
        // Both were down before the screen locked, and are let go under it.
        state.input_capture_connections.down_keys.insert(KEY_A);
        state
            .input_capture_connections
            .down_buttons
            .insert(BUTTON_LEFT);
        state.locked = true;
        assert_eq!(
            state.intercept_input_capture(&key_event(KEY_A, KeyState::Released)),
            CaptureRoute::Local,
            "a locked screen takes the release itself"
        );
        assert_eq!(
            state.intercept_input_capture(&button_event(BUTTON_LEFT, ButtonState::Released)),
            CaptureRoute::Local
        );
        assert!(
            !state.input_capture_connections.down_keys.contains(&KEY_A),
            "a key released under the lock is not held at the next activation"
        );
        assert!(!state
            .input_capture_connections
            .down_buttons
            .contains(&BUTTON_LEFT));

        // One pressed into the lock screen is held, so the next activation
        // records it and its release stays local instead of reaching EIS as a
        // release with no press.
        assert_eq!(
            state.intercept_input_capture(&key_event(KEY_A, KeyState::Pressed)),
            CaptureRoute::Local
        );
        assert_eq!(
            state.intercept_input_capture(&button_event(BUTTON_LEFT, ButtonState::Pressed)),
            CaptureRoute::Local
        );
        assert!(state.input_capture_connections.down_keys.contains(&KEY_A));
        assert!(state
            .input_capture_connections
            .down_buttons
            .contains(&BUTTON_LEFT));
    }

    /// What a disconnect must leave behind, whatever route tore the session
    /// down: no active capture, no connection, nothing latched, and the seat
    /// letting go of what the dead session held.
    ///
    /// The suppression `deactivate_input_capture` just opened is *not* one of
    /// them. It is the physical release of a key the dead session was still
    /// holding: the press went over EI, the local clients never saw it, and
    /// swallowing the release is what keeps them from being handed one for a
    /// press that never existed. Clearing it here — keyed by keycode, not by
    /// session — threw away a live desk's pending releases along with the dead
    /// session's. A record whose release can never arrive is dropped by the
    /// next press of that key instead, which is the only event that can prove
    /// it will never close.
    #[test]
    fn a_disconnect_keeps_the_release_of_a_key_the_dead_session_held() {
        let mut state = test_state();
        let session = test_session();
        portal_session(&mut state, &session, Vec::new());
        state.input_capture_connections.active = Some(capture(&session));
        state.input_capture_connections.ctrl = true;
        capture_key(&mut state, LEFT_CTRL, KeyState::Pressed);
        state
            .input_capture_connections
            .active
            .as_mut()
            .expect("active")
            .captured_keys
            .insert(LEFT_CTRL);

        state.input_capture_disconnected(&session);

        assert!(state.input_capture_connections.active.is_none());
        assert!(state.input_capture_connections.live.is_empty());
        assert!(state.input_capture_connections.modifiers.is_none());
        assert!(!state.input_capture_connections.ctrl && !state.input_capture_connections.alt);
        assert!(
            state
                .input_capture_connections
                .suppressed_keys
                .contains(&LEFT_CTRL),
            "the release the dead session was holding still has an owner"
        );
        assert!(state
            .input_capture_connections
            .suppressed_buttons
            .is_empty());
        assert!(
            !state
                .seat
                .get_keyboard()
                .expect("keyboard")
                .modifier_state()
                .ctrl,
            "the seat let go of the Ctrl the dead session held"
        );

        // The physical release that follows is the capture's to swallow: it
        // closes its record without reaching a local client that never saw the
        // press.
        assert_eq!(
            state.intercept_input_capture(&key_event(LEFT_CTRL, KeyState::Released)),
            CaptureRoute::Intercepted
        );
        assert!(state.input_capture_connections.suppressed_keys.is_empty());

        // And the suppression does not outlive its release: the next press of
        // the key is the desk's, and so is its release.
        assert_eq!(
            state.intercept_input_capture(&key_event(LEFT_CTRL, KeyState::Pressed)),
            CaptureRoute::Local
        );
        assert_eq!(
            state.intercept_input_capture(&key_event(LEFT_CTRL, KeyState::Released)),
            CaptureRoute::Local
        );
    }

    /// A teardown has to take the EI source with it, whatever route reached
    /// it. The source owns the socket: a teardown that only drops the `live`
    /// entry leaves the fd open in the loop, and the source's callback still
    /// carries the dead session's path — so a reconnect for that path would
    /// dispatch the old connection's events into the new entry.
    #[test]
    fn a_disconnect_removes_the_ei_source_from_the_loop() {
        let mut state = test_state();
        let session = test_session();
        crate::dbus_util::lock_unpoisoned(&state.input_capture_shared.0)
            .sessions
            .insert(
                session.clone(),
                Session {
                    generation: 1,
                    app_id: "org.example.App".into(),
                    started: true,
                    capabilities: SUPPORTED_CAPABILITIES,
                    enabled: true,
                    eis: true,
                    barriers: Vec::new(),
                },
            );
        let (compositor, mut client) = std::os::unix::net::UnixStream::pair().expect("socketpair");
        state.connect_input_capture_eis(session.clone(), 1, compositor, SUPPORTED_CAPABILITIES);
        assert!(state.input_capture_connections.live.contains_key(&session));

        client.set_nonblocking(true).expect("nonblocking");
        assert!(
            !ei_peer_closed(&mut client),
            "the socket is open while the session lives"
        );

        state.input_capture_disconnected(&session);

        assert!(!state.input_capture_connections.live.contains_key(&session));
        assert!(
            ei_peer_closed(&mut client),
            "the source left the loop, so the dead session's socket is closed"
        );
    }

    /// Drains a non-blocking EI socket and reports whether the peer closed it.
    /// `false` means the fd is still open and merely idle — the source that
    /// owns it is still sitting in the loop.
    fn ei_peer_closed(socket: &mut std::os::unix::net::UnixStream) -> bool {
        let mut buf = [0u8; 64];
        loop {
            match std::io::Read::read(socket, &mut buf) {
                Ok(0) => return true,
                Ok(_) => {}
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => return false,
                Err(e) => panic!("read from the EI peer failed: {e}"),
            }
        }
    }

    #[test]
    fn only_finger_zero_deltas_stop_scroll_axes() {
        assert_eq!(
            scroll_stop_axes(AxisSource::Finger, Some(0.0), Some(3.0)),
            (true, false)
        );
        assert_eq!(
            scroll_stop_axes(AxisSource::Wheel, Some(0.0), Some(0.0)),
            (false, false)
        );
    }

    #[test]
    fn reis_accepts_a_receiver_context() {
        let (client, server) = std::os::unix::net::UnixStream::pair().unwrap();
        let client = std::thread::spawn(move || {
            reis::ei::Context::new(client)
                .unwrap()
                .handshake_blocking(
                    "input-capture-test",
                    reis::ei::handshake::ContextType::Receiver,
                )
                .map(|_| ())
        });
        let context = eis::Context::new(server).unwrap();
        let source = EisRequestSource::new(context, 1);
        let mut event_loop = smithay::reexports::calloop::EventLoop::<bool>::try_new().unwrap();
        event_loop
            .handle()
            .insert_source(source, |event, connection, connected| {
                if matches!(event, Ok(EisRequestSourceEvent::Connected)) {
                    assert_eq!(
                        connection.context_type(),
                        eis::handshake::ContextType::Receiver
                    );
                    let _ =
                        connection.add_seat(Some("test"), BitFlags::<DeviceCapability>::empty());
                    connection.flush()?;
                    *connected = true;
                }
                Ok(PostAction::Continue)
            })
            .unwrap();
        let mut connected = false;
        while !connected {
            event_loop
                .dispatch(std::time::Duration::from_secs(1), &mut connected)
                .unwrap();
        }
        client.join().unwrap().unwrap();
    }

    /// A capture that ends with keys and buttons still held has to let go of
    /// them in the peer, before it is told to stop emulating.
    ///
    /// The peer's own input state is the one that stays latched: the press went
    /// out over EI, and `stop_emulating` only marks the end of a sequence. The
    /// protocol's own note is that "a client should send the corresponding
    /// events before stop_emulating to avoid any ambiguity", so a capture that
    /// ends mid-chord — the barrier crossed back through, `Ctrl+Alt+Escape`, the
    /// session being suspended — otherwise leaves the remote session convinced
    /// Ctrl is down and repeating it into whatever has focus there.
    #[test]
    fn a_capture_that_ends_mid_chord_releases_its_keys_over_ei() {
        let (event_loop, mut state, received, peer, session) = peer_capture(Vec::new());

        assert!(state.activate_input_capture(session.clone(), 1, (10.0, 10.0).into(), None));
        // A chord typed into the capture: a modifier and a button, both still
        // down when the session ends.
        assert_eq!(
            state.intercept_input_capture(&key_event(LEFT_CTRL, KeyState::Pressed)),
            CaptureRoute::Intercepted
        );
        assert_eq!(
            state.intercept_input_capture(&button_event(BTN_LEFT, ButtonState::Pressed)),
            CaptureRoute::Intercepted
        );
        {
            let active = state
                .input_capture_connections
                .active
                .as_ref()
                .expect("active");
            assert!(active.captured_keys.contains(&LEFT_CTRL));
            assert!(active.captured_buttons.contains(&BTN_LEFT));
        }

        state.deactivate_input_capture();
        assert!(state.input_capture_connections.active.is_none());

        // Everything the fix sends is written before `stop_emulating`, so once
        // the peer has seen the stop it has seen the releases as well.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let stop = loop {
            if let Some(index) = received
                .lock()
                .unwrap()
                .iter()
                .position(|event| matches!(event, reis::event::EiEvent::DeviceStopEmulating(_)))
            {
                break index;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the peer was never told the capture stopped"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        };
        let received = received.lock().unwrap();
        let before_stop = &received[..stop];

        let position =
            |wanted: &dyn Fn(&reis::event::EiEvent) -> bool| before_stop.iter().position(wanted);
        let pressed = position(&|event| {
            matches!(
                event,
                reis::event::EiEvent::KeyboardKey(key)
                    if key.key == LEFT_CTRL && key.state == eis::keyboard::KeyState::Press
            )
        })
        .expect("the peer was sent the Ctrl press");
        let released = position(&|event| {
            matches!(
                event,
                reis::event::EiEvent::KeyboardKey(key)
                    if key.key == LEFT_CTRL && key.state == eis::keyboard::KeyState::Released
            )
        })
        .expect("the peer was sent the release of the key the capture held");
        assert!(
            pressed < released,
            "the release follows the press it closes"
        );
        let button_pressed = position(&|event| {
            matches!(
                event,
                reis::event::EiEvent::Button(button)
                    if button.button == BTN_LEFT && button.state == eis::button::ButtonState::Press
            )
        })
        .expect("the peer was sent the button press");
        let button_released = position(&|event| {
            matches!(
                event,
                reis::event::EiEvent::Button(button)
                    if button.button == BTN_LEFT
                        && button.state == eis::button::ButtonState::Released
            )
        })
        .expect("the peer was sent the release of the button the capture held");
        assert!(button_pressed < button_released);

        // And its idea of the modifiers is brought up to date first: the peer
        // was holding the capture's Ctrl, and the last word it gets about
        // modifiers before the stop has nothing depressed.
        assert!(
            before_stop.iter().any(
                |event| matches!(event, reis::event::EiEvent::KeyboardModifiers(mods) if mods.depressed != 0)
            ),
            "the peer was holding the capture's Ctrl"
        );
        let last = before_stop.iter().rev().find_map(|event| match event {
            reis::event::EiEvent::KeyboardModifiers(mods) => Some(mods.depressed),
            _ => None,
        });
        assert_eq!(
            last,
            Some(0),
            "the peer is told no modifier is depressed before it stops emulating"
        );

        drop(received);
        drop(state);
        drop(event_loop);
        peer.join().expect("peer thread");
    }

    /// The emergency chord is the compositor's own key: it is never sent over
    /// EI, so the peer must not be handed a release for a press it never saw.
    /// Recording the chord's Escape in `captured_keys` before suspending — it
    /// was put there so `release_peer_input` would close a press that had only
    /// ever gone into the seat — sent exactly that unmatched release, which is
    /// the event both sides of the protocol are told to avoid.
    #[test]
    fn the_escape_chord_sends_the_peer_no_unmatched_release() {
        let (event_loop, mut state, received, peer, session) = peer_capture(Vec::new());
        assert!(state.activate_input_capture(session.clone(), 1, (10.0, 10.0).into(), None));

        for code in [LEFT_CTRL, LEFT_ALT] {
            assert_eq!(
                state.intercept_input_capture(&key_event(code, KeyState::Pressed)),
                CaptureRoute::Intercepted
            );
        }
        assert_eq!(
            state.intercept_input_capture(&key_event(ESCAPE, KeyState::Pressed)),
            CaptureRoute::Intercepted
        );
        assert!(
            state.input_capture_connections.active.is_none(),
            "the chord suspended the capture"
        );

        drop(state);
        drop(event_loop);
        peer.join().expect("peer thread");
        let received = received.lock().unwrap();

        assert!(
            !received.iter().any(|event| matches!(
                event,
                reis::event::EiEvent::KeyboardKey(key) if key.key == ESCAPE
            )),
            "the peer was sent an Escape, or the release of one, that it never saw pressed"
        );
        // The modifiers the capture was holding are still closed out on the
        // wire, so the assertion above is not a capture that sent nothing.
        for wanted in [
            eis::keyboard::KeyState::Press,
            eis::keyboard::KeyState::Released,
        ] {
            assert!(
                received.iter().any(|event| matches!(
                    event,
                    reis::event::EiEvent::KeyboardKey(key)
                        if key.key == LEFT_CTRL && key.state == wanted
                )),
                "the peer saw the Ctrl press and its release"
            );
        }
    }

    /// An absolute pointer names a fraction of the whole glass, not of one
    /// output: the local path scales it across the layout's bounding box, while
    /// the capture paths folded it onto whichever output the space happened to
    /// list first. Every captured position then landed on that monitor, and a
    /// barrier on any other monitor could never be crossed from an absolute
    /// device.
    #[test]
    fn an_absolute_pointer_is_read_across_the_whole_glass() {
        use smithay::output::{Mode, Output, PhysicalProperties, Subpixel};
        use smithay::utils::Transform;

        // Two 1920x1080 monitors side by side, with the capture armed on the
        // right edge of the second one.
        let barrier = Barrier {
            id: 1,
            x1: 3840,
            y1: 0,
            x2: 3840,
            y2: 1080,
        };
        let (event_loop, mut state, _received, peer, session) = peer_capture(vec![barrier]);
        // The handles stay alive for the test: dropping one takes its screen
        // off the space.
        let outputs = [0, 1920]
            .into_iter()
            .enumerate()
            .map(|(index, x)| {
                let output = Output::new(
                    format!("TEST-{}", index + 1),
                    PhysicalProperties {
                        size: (0, 0).into(),
                        subpixel: Subpixel::Unknown,
                        make: "Viewport".to_owned(),
                        model: "Test".to_owned(),
                        serial_number: String::new(),
                    },
                );
                let mode = Mode {
                    size: (1920, 1080).into(),
                    refresh: 60_000,
                };
                output.change_current_state(
                    Some(mode),
                    Some(Transform::Normal),
                    None,
                    Some((0, 0).into()),
                );
                output.set_preferred(mode);
                state.map_output_at(&output, (x, 0));
                output
            })
            .collect::<Vec<_>>();
        state
            .seat
            .get_pointer()
            .expect("a pointer")
            .set_location((3000.0, 500.0).into());

        // The far right of the glass: past the second monitor's 3840th column,
        // and nowhere near the first monitor the old code folded it onto.
        assert_eq!(
            state.intercept_input_capture(&absolute_event(1.0, 500.0 / 1080.0)),
            CaptureRoute::Intercepted,
            "the barrier on the second monitor was crossed"
        );
        assert_eq!(
            state
                .input_capture_connections
                .active
                .as_ref()
                .map(|active| active.session.clone()),
            Some(session),
            "the motion activated the session whose barrier it crossed"
        );

        drop(outputs);
        drop(state);
        drop(event_loop);
        peer.join().expect("peer thread");
    }

    /// A client that stops reading for a moment is not a client that left.
    ///
    /// The EI socket is non-blocking and `reis` keeps whatever `flush` could
    /// not write, so `flush` reporting `WouldBlock` just means the peer is
    /// behind — which a burst of captured motion produces routinely. Every
    /// flush site used to treat that as a disconnect and tore a live session
    /// down; `flush_ei` has to carry the queue to the next flush instead.
    #[test]
    fn a_full_ei_socket_is_not_a_disconnect() {
        use std::{
            io::{ErrorKind, Read as _, Write as _},
            time::Duration,
        };

        let (client, server) = std::os::unix::net::UnixStream::pair().unwrap();
        // Both share the socket with the descriptions reis builds: filling one
        // end is what a peer that stopped reading does, and draining the other
        // is what it does when it catches up.
        let mut filler = server.try_clone().unwrap();
        filler.set_nonblocking(true).unwrap();
        let mut drain = client.try_clone().unwrap();
        drain.set_nonblocking(true).unwrap();

        let (handshaken, handshake_done) = std::sync::mpsc::channel();
        let (release, released) = std::sync::mpsc::channel::<()>();
        let peer = std::thread::spawn(move || {
            reis::ei::Context::new(client)
                .unwrap()
                .handshake_blocking(
                    "input-capture-test",
                    reis::ei::handshake::ContextType::Receiver,
                )
                .unwrap();
            handshaken.send(()).unwrap();
            // Connected, but deaf: the socket fills instead of draining.
            let _ = released.recv();
        });

        #[derive(Default)]
        struct Probe {
            connected: bool,
            connection: Option<reis::request::Connection>,
        }

        let context = eis::Context::new(server).unwrap();
        let mut event_loop = smithay::reexports::calloop::EventLoop::<Probe>::try_new().unwrap();
        event_loop
            .handle()
            .insert_source(
                EisRequestSource::new(context, 1),
                |event, connection, state| {
                    if matches!(event, Ok(EisRequestSourceEvent::Connected)) {
                        state.connected = true;
                        state.connection = Some(connection.clone());
                        // The handshake reply sits in reis's buffer until the
                        // server flushes it.
                        flush_ei(connection)?;
                    }
                    Ok(PostAction::Continue)
                },
            )
            .unwrap();
        let mut probe = Probe::default();
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while !probe.connected {
            assert!(
                std::time::Instant::now() < deadline,
                "the EI handshake never completed"
            );
            event_loop
                .dispatch(Duration::from_millis(20), &mut probe)
                .unwrap();
        }
        handshake_done
            .recv_timeout(Duration::from_secs(10))
            .unwrap();
        let connection = probe.connection.clone().expect("a connected session");

        // Fill the socket the way a burst of motion would. `write_all` reports
        // how much went in by looping itself, and a full buffer surfaces as
        // the `WouldBlock` that ends the fill.
        loop {
            if let Err(e) = filler.write_all(&[0u8; 8192]) {
                assert_eq!(e.kind(), ErrorKind::WouldBlock, "filling the socket failed");
                break;
            }
        }
        let _ = connection.add_seat(Some("test"), BitFlags::<DeviceCapability>::empty());
        let err = connection
            .flush()
            .expect_err("the peer has read nothing, so the queue is full");
        assert_eq!(
            std::io::Error::from(err).kind(),
            ErrorKind::WouldBlock,
            "a full socket reports WouldBlock, and the session is still alive"
        );
        flush_ei(&connection).expect("a full socket is not a disconnect");

        // Nothing was dropped either: the queued seat goes out as soon as the
        // peer reads again, which is exactly what the retry relies on.
        loop {
            match drain.read(&mut [0u8; 8192]) {
                Ok(0) | Err(_) => break,
                Ok(_) => {}
            }
        }
        flush_ei(&connection).expect("the retry completes once the peer reads");

        drop(release);
        peer.join().unwrap();
    }
}
