// SPDX-License-Identifier: GPL-3.0-or-later
//
// Global shortcuts: keys an application hears without having focus.
//
// Push-to-talk in a chat program, start and stop in a recorder, next track in
// a player that is not playing on this desk. All of them want a chord that
// fires while somebody is typing in another window, and on X11 all of them got
// it by grabbing the key from the server. There is no such call on Wayland,
// deliberately — a client that can grab a chord can grab every chord — so the
// replacement is `org.freedesktop.portal.GlobalShortcuts`: the application
// describes the shortcuts it wants, the compositor asks the person at the
// machine, and what fires afterwards arrives as a signal rather than as a key.
//
// Which makes this compositor the only thing in the session that can answer
// it. The chord has to be resolved before the focused client sees the key, and
// this is what resolves every other chord already — the binding table in
// `binding.rs`, matched inside the one input path in `input.rs`.
//
// **A grant is remembered, and a remote-desktop grant is not.** That looks
// inconsistent beside `screencast::remote`, which refuses to write a grant
// down at all, so it is worth saying why they differ. A remembered
// remote-desktop grant is a process that can type anything into this machine
// on the strength of a blob in a file. A remembered shortcut is one chord
// reaching one application, only while that application is running and holding
// a session, and the alternative is asking the same question at every login
// for the same push-to-talk key — which trains somebody to press Enter on a
// dialogue they have stopped reading. The spec's own model is that shortcuts
// persist; this follows it, and the record says which application asked for
// which chord so it can be read and deleted.
//
// The bus side runs on the portal thread and the deciding happens on the
// compositor's, which is the shape every other portal here takes: a message
// over a channel, an answer over a one-shot reply channel, and the chooser in
// between.

use crate::dbus::sync::{EmitSignalExt as _, ObjectServerExt as _};
use std::collections::HashMap;
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};

use smithay::input::keyboard::Keysym;
use zbus::{ObjectPath, OwnedObjectPath, OwnedVariant, Variant};

use crate::screencast::portal::{called_by_frontend, Sessions};

const RESPONSE_SUCCESS: u32 = 0;
const RESPONSE_CANCELLED: u32 = 1;
const RESPONSE_FAILED: u32 = 2;

/// The most shortcuts one request may put in front of the person.
///
/// The picker draws one row per shortcut, and the list arrives over the bus
/// from an application; without a cap an application can ask for a dialogue
/// longer than the screen and make the person answering it scroll past a
/// thousand rows that are all the same question. Past this many the extra
/// requests are dropped rather than the whole list refused, because the
/// shortcuts before the cap are still shortcuts somebody may want — and the
/// frontend is told only what survived, which the interface already allows.
const MAX_SHORTCUTS_PER_PICKER: usize = 64;

/// The most live GlobalShortcuts sessions kept at once, matching
/// `MAX_REMOTE_SESSIONS` in `screencast::remote`.
const MAX_SHORTCUT_SESSIONS: usize = 32;

/// How long the event loop waits for the bus to take one shortcut signal.
/// Matches `notification.rs`.
const SIGNAL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(1);

const INTERFACE: &str = "org.freedesktop.impl.portal.GlobalShortcuts";
const OBJECT_PATH: &str = "/org/freedesktop/portal/desktop";

/// One shortcut an application is asking for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Requested {
    /// The application's own name for it. It comes back on every activation,
    /// so this is how the application knows which of its shortcuts fired.
    pub id: String,
    /// What it is for, in the application's words. The only thing in the
    /// dialogue that explains why the key is being asked for.
    pub description: String,
    /// The chord the application would like, as the portal spells it —
    /// `LOGO+SHIFT+s`. Empty where the application left the choice to the
    /// desktop, which this compositor cannot make for it; see
    /// [`Granted::from_request`].
    pub trigger: String,
}

/// One shortcut that has been granted, as the compositor holds it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Granted {
    pub id: String,
    pub description: String,
    /// The chord, spelled as a config file spells it.
    pub chord: String,
    /// What actually matches a key press. Parsed once here rather than on
    /// every keystroke.
    pub modifiers: crate::binding::Modifiers,
    pub keysym: u32,
}

impl Granted {
    /// A request turned into something that can match a key, or nothing.
    ///
    /// Three ways to get nothing, and all of them are in the application's
    /// hands. A trigger this keymap cannot parse — a chord naming a modifier
    /// that does not exist, or a key xkb has never heard of — cannot be
    /// matched against a press, so granting it would be agreeing to something
    /// that can never happen. An empty trigger is the portal's way of saying
    /// "you choose" — which needs a shortcut editor to choose *in*, and there
    /// is none here; a compositor that invented a chord instead would be
    /// handing out a key nobody asked for and nobody can see. And a
    /// modifier-less printable key is refused: the shortcut fires while
    /// somebody is typing into another window, so `a` alone would make an
    /// approved application a keylogger. Printable keys need Ctrl, Alt or
    /// Super held — a chord rather than a character — while function, media
    /// and navigation keys are safe exactly because they never type anything.
    pub fn from_request(request: &Requested) -> Option<Self> {
        let binding = crate::binding::parse_chord(request.trigger.trim())?;
        // A key, not a mouse button or the wheel. `parse_chord` accepts those
        // because a config file may bind them; a global shortcut is a
        // keyboard shortcut, and a button that fired one would swallow a click
        // somewhere across the desktop.
        if binding.keysym == 0 {
            return None;
        }
        // Shift is not a guard: it only chooses which character a printable
        // key produces, and the character is still somebody's password.
        let command_modifier =
            binding.modifiers.ctrl || binding.modifiers.alt || binding.modifiers.logo;
        if Self::printable_keysym(binding.keysym) && !command_modifier {
            return None;
        }
        Some(Self {
            id: request.id.clone(),
            description: request.description.clone(),
            chord: binding.chord(),
            modifiers: binding.modifiers,
            keysym: binding.keysym,
        })
    }

    /// Whether this keysym types a character.
    ///
    /// xkb answers this: a keysym that maps to a UTF-32 code point is a
    /// character, and one that does not is a function, media, navigation or
    /// modifier key. That covers the keypad digits and the Unicode ranges
    /// without this file having to carry a table of keysyms and keep it true.
    fn printable_keysym(keysym: u32) -> bool {
        let codepoint = smithay::input::keyboard::xkb::keysym_to_utf32(Keysym::new(keysym));
        char::from_u32(codepoint).is_some_and(|character| !character.is_control())
    }

    /// What the frontend is told about this shortcut.
    ///
    /// `trigger_description` is what the application shows in its own
    /// settings, so it is the chord spelled the way the desktop spells it —
    /// the same string the dialogue showed the person who agreed to it.
    pub fn described(&self) -> HashMap<String, OwnedVariant> {
        HashMap::from([
            ("description".to_owned(), owned(self.description.as_str())),
            ("trigger_description".to_owned(), owned(self.chord.as_str())),
        ])
    }
}

/// A value the way D-Bus carries it.
///
/// Infallible for everything here: only file descriptors can fail to be owned,
/// and a shortcut description is never one.
pub use crate::dbus_util::owned;

/// One granted shortcut, as the compositor holds it while the session lives.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Grant {
    /// The session it belongs to, which is what a signal names and what
    /// closing takes away.
    pub session: OwnedObjectPath,
    pub app_id: String,
    pub shortcut: Granted,
}

/// A shortcut that has just fired, named the way the signal names it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fired {
    pub session: OwnedObjectPath,
    pub id: String,
}

/// What the bus thread asks the compositor to do.
#[derive(Debug)]
pub enum Message {
    /// An application wants these shortcuts. The answer is what it may have.
    Bind {
        app_id: String,
        session: OwnedObjectPath,
        shortcuts: Vec<Requested>,
        reply: async_channel::Sender<Result<Vec<Granted>, String>>,
    },
    /// What does this session already hold?
    List {
        session: OwnedObjectPath,
        reply: async_channel::Sender<Result<Vec<Granted>, String>>,
    },
    /// The session ended: the frontend closed it, or the application went
    /// away. Either way the chords stop firing.
    Close { session: OwnedObjectPath },
}

/// The connection the `Activated` and `Deactivated` signals go out on.
///
/// Set once the portal object is on the bus, and read from the compositor
/// thread when a chord fires. Shared rather than passed because the compositor
/// is not the side that built the connection — see `appearance::start`, where
/// every portal interface on this bus name is served from one.
///
/// The mutex guards the slot, nothing more. Anything reading the connection
/// clones it out and lets the lock go first: an emit is socket I/O, and this
/// runs on the event loop.
#[derive(Clone, Default)]
pub struct Signals(crate::dbus_util::BusSignals);

impl Signals {
    pub fn set_connection(&self, connection: crate::dbus::sync::Connection) {
        self.0.set_connection(connection);
    }

    /// Tell the frontend a shortcut fired, or stopped firing.
    ///
    /// The timestamp is the event's own, in microseconds, because that is what
    /// the interface asks for: an application deciding whether a
    /// push-to-talk key is still held wants when the key moved, not when a
    /// D-Bus message happened to be written.
    pub fn emit(&self, activated: bool, session: &OwnedObjectPath, id: &str, timestamp: u64) {
        // Clone the connection out and drop the lock before writing to the
        // socket. This runs on the event loop, for the press *and* the release
        // of every granted chord; an emit that held the mutex across its
        // blocking write would let a slow or wedged session bus stall input
        // and rendering together, and a wedged bus would hold the lock away
        // from `set_connection` besides. The lock is worth microseconds, not
        // round trips.
        let Some(connection) = self.0.connection() else {
            return;
        };
        let member = if activated {
            "Activated"
        } else {
            "Deactivated"
        };
        let options: HashMap<String, OwnedVariant> = HashMap::new();
        let session = session.clone();
        let id_owned = id.to_owned();
        emit_with_timeout(SIGNAL_TIMEOUT, member, id, move || {
            connection.emit_blocking(
                None::<&str>,
                OBJECT_PATH,
                INTERFACE,
                member,
                &(session.as_ref(), id_owned.as_str(), timestamp, options),
            )
        });
    }
}

/// Run one blocking shortcut signal emit on a deadline thread so a wedged
/// session bus cannot stall input and rendering on the event loop.
fn emit_with_timeout(
    timeout: std::time::Duration,
    member: &'static str,
    id: &str,
    emit: impl FnOnce() -> zbus::Result<()> + Send + 'static,
) -> bool {
    match crate::dbus_util::with_deadline(timeout, "shortcut-signal", emit) {
        crate::dbus_util::Deadline::Answered(Ok(())) => true,
        crate::dbus_util::Deadline::Answered(Err(e)) => {
            tracing::warn!("shortcuts: could not say {member} for {id}: {e}");
            false
        }
        crate::dbus_util::Deadline::Expired => {
            tracing::warn!(
                "shortcuts: could not say {member} for {id}: the bus did not take it within {timeout:?}"
            );
            false
        }
        crate::dbus_util::Deadline::Unspawned(error) => {
            tracing::warn!(
                "shortcuts: could not say {member} for {id}: no deadline thread: {error}"
            );
            false
        }
    }
}

/// Counter for temporary save filenames, so two saves in the same nanosecond
/// still differ. Matches `settings.rs`.
static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

fn temp_path(path: &Path) -> PathBuf {
    let unique = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos() as u64)
        .unwrap_or(0);
    path.with_file_name(format!(
        ".{}.{}.{unique:x}-{nanos:x}.tmp",
        path.file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("shortcuts"),
        std::process::id()
    ))
}

/// Write `text` to `path` atomically via a unique 0600 temp file created with
/// `O_NOFOLLOW`, syncing both file contents and parent directory entry.
/// Refuses to overwrite a symlink or non-regular file, matching `settings.rs`.
fn write_atomic(path: &Path, text: &str) -> std::io::Result<()> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "refusing to overwrite a symbolic link",
            ));
        }
        Ok(meta) if !meta.file_type().is_file() => {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "refusing to overwrite a non-regular file",
            ));
        }
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }

    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            let _ = std::fs::create_dir_all(parent);
        }
    }

    let temp = temp_path(path);
    let written = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&temp)
        .and_then(|mut file| {
            use std::io::Write as _;
            file.write_all(text.as_bytes())?;
            file.sync_all()
        })
        .and_then(|()| std::fs::rename(&temp, path));
    if let Err(e) = written {
        let _ = std::fs::remove_file(&temp);
        return Err(e);
    }
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            if let Ok(dir) = std::fs::File::open(parent) {
                let _ = dir.sync_all();
            }
        }
    }
    Ok(())
}

struct SaveJob {
    path: PathBuf,
    text: String,
}

#[derive(Default)]
struct WriterState {
    /// Bounded single-slot queue: rapid saves overwrite the pending snapshot
    /// so the writer thread always persists the latest state without growing
    /// memory or blocking the compositor event loop.
    pending: Option<SaveJob>,
    writing: bool,
    stop: bool,
}

/// Bounded background writer for [`Store`], spawned lazily on the first save
/// and flushed/joined on drop.
#[derive(Default)]
struct Writer {
    shared: Arc<(Mutex<WriterState>, Condvar)>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl std::fmt::Debug for Writer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Writer")
            .field("running", &self.handle.is_some())
            .finish()
    }
}

impl Writer {
    fn enqueue(&mut self, job: SaveJob) {
        if self.handle.is_none() {
            let shared = self.shared.clone();
            match std::thread::Builder::new()
                .name("shortcuts-save".to_owned())
                .spawn(move || {
                    let (lock, cv) = &*shared;
                    loop {
                        let job = {
                            let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
                            loop {
                                if let Some(job) = state.pending.take() {
                                    state.writing = true;
                                    break job;
                                }
                                if state.stop {
                                    return;
                                }
                                state = cv.wait(state).unwrap_or_else(|e| e.into_inner());
                            }
                        };
                        if let Err(e) = write_atomic(&job.path, &job.text) {
                            tracing::warn!(
                                "shortcuts: could not write {}: {e}",
                                job.path.display()
                            );
                        }
                        let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
                        state.writing = false;
                        cv.notify_all();
                    }
                }) {
                Ok(handle) => self.handle = Some(handle),
                Err(e) => {
                    tracing::warn!("shortcuts: could not start save writer: {e}");
                    return;
                }
            }
        }
        let (lock, cv) = &*self.shared;
        let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
        state.pending = Some(job);
        cv.notify_all();
    }

    #[cfg(test)]
    fn flush(&self) {
        if self.handle.is_none() {
            return;
        }
        let (lock, cv) = &*self.shared;
        let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
        while state.pending.is_some() || state.writing {
            state = cv.wait(state).unwrap_or_else(|e| e.into_inner());
        }
    }
}

impl Drop for Writer {
    fn drop(&mut self) {
        if let Some(handle) = self.handle.take() {
            let (lock, cv) = &*self.shared;
            {
                let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
                state.stop = true;
                cv.notify_all();
            }
            let _ = handle.join();
        }
    }
}

/// Which application asked for what, kept between sessions.
///
/// Keyed by app id, because that is what the person agreed about: "Discord may
/// hear Mod4+grave" outlives the session handle it was granted through, and
/// the next session that application opens is the same application. An app id
/// the frontend could not determine is never written down — an empty key would
/// pool every unidentifiable application into one grant, and the first of them
/// to ask would be agreeing on behalf of the rest.
#[derive(Debug, Default)]
pub struct Store {
    /// app id → shortcut id → the chord that was agreed to.
    granted: HashMap<String, HashMap<String, String>>,
    path: Option<PathBuf>,
    writer: Writer,
}

impl Store {
    /// Read what was agreed to before, from the state directory.
    ///
    /// A file that is missing, unreadable or malformed is an empty store: the
    /// consequence is one dialogue that could have been skipped, and the
    /// alternative — refusing to start, or granting on a guess — is worse in
    /// both directions.
    pub fn load(path: Option<PathBuf>) -> Self {
        let granted = path
            .as_ref()
            .and_then(|path| std::fs::read_to_string(path).ok())
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_default();
        Self {
            granted,
            path,
            writer: Writer::default(),
        }
    }

    /// Where the record lives, beside the saved layout.
    pub fn default_path() -> Option<PathBuf> {
        let base = std::env::var_os("XDG_STATE_HOME")
            .map(PathBuf::from)
            .or_else(|| {
                std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".local/state"))
            })?;
        Some(base.join("viewport/shortcuts.json"))
    }

    /// Whether this application already agreed to exactly these chords.
    ///
    /// Exactly, rather than "at least": an application that changes a
    /// shortcut's chord between versions is asking a new question, and one
    /// that adds a shortcut is asking about the new one. Anything not covered
    /// sends the whole request back to the dialogue, so what is on screen is
    /// always the full list the application will end up holding.
    pub fn covers(&self, app_id: &str, shortcuts: &[Granted]) -> bool {
        if app_id.is_empty() || shortcuts.is_empty() {
            return false;
        }
        let Some(known) = self.granted.get(app_id) else {
            return false;
        };
        // A removed shortcut is a different agreement too. Checking only the
        // requested entries would treat every subset of an old grant as covered.
        if known.len() != shortcuts.len() {
            return false;
        }
        shortcuts
            .iter()
            .all(|shortcut| known.get(&shortcut.id) == Some(&shortcut.chord))
    }

    /// Write down what was just agreed to.
    ///
    /// An empty list is no agreement at all, and leaves what was there
    /// alone: the picker-confirm path reaches this only with what truly
    /// entered the table, which is empty when every chord was refused as a
    /// duplicate. Remembering that as the application's set would erase a
    /// grant the person gave earlier and turn a refusal meant for one
    /// session into a revoked consent.
    pub fn remember(&mut self, app_id: &str, shortcuts: &[Granted]) {
        if app_id.is_empty() || shortcuts.is_empty() {
            return;
        }
        // BindShortcuts describes what the application wants now. Replace the
        // remembered set rather than merging it, so a shortcut the person saw
        // removed is not silently granted again from an older consent later.
        let known = shortcuts
            .iter()
            .map(|shortcut| (shortcut.id.clone(), shortcut.chord.clone()))
            .collect();
        self.granted.insert(app_id.to_owned(), known);
        self.save();
    }

    fn save(&mut self) {
        let Some(path) = self.path.clone() else {
            return;
        };
        let text = match serde_json::to_string_pretty(&self.granted) {
            Ok(text) => text,
            Err(e) => return tracing::warn!("shortcuts: could not describe what was granted: {e}"),
        };
        self.writer.enqueue(SaveJob { path, text });
    }

    #[cfg(test)]
    fn flush(&self) {
        self.writer.flush();
    }
}

/// "one shortcut" or "three shortcuts", for a log line.
///
/// Small, and here rather than at each call site because every line that says
/// how many shortcuts something asked for reads better with the noun attached
/// and worse with a stray plural.
pub fn count(n: usize) -> String {
    if n == 1 {
        "1 shortcut".to_owned()
    } else {
        format!("{n} shortcuts")
    }
}

/// One session's bus-side bookkeeping.
///
/// `app_id` is what `BindShortcuts` needs and does not carry; `owner` is
/// who created the session — the portal frontend's connection — and is what
/// the departure watcher matches against, for the same two reasons
/// `screencast::portal::Session.owner` exists: a frontend that crashes
/// never calls `Close`, and a session whose owner is gone has nobody left
/// to hear its chords.
#[derive(Debug, Default)]
struct SessionInfo {
    app_id: String,
    owner: Option<String>,
}

/// The object on the bus.
#[derive(Clone)]
pub struct GlobalShortcuts {
    sender: smithay::reexports::calloop::channel::Sender<Message>,
    /// Only to answer the one question this interface shares with the others:
    /// whether a call came from the portal frontend. The session table itself
    /// is the compositor's, because the compositor is what a chord reaches.
    sessions: Sessions,
    /// Which application each session belongs to, as the frontend named it,
    /// beside which frontend connection created it. Kept here because
    /// `BindShortcuts` does not carry the app id and `CreateSession` does.
    infos: Arc<Mutex<HashMap<OwnedObjectPath, SessionInfo>>>,
    /// The connection the session objects are served on, once there is one,
    /// so a session abandoned by a dead frontend can be taken off the bus as
    /// well as out of this table.
    connection: Arc<Mutex<Option<crate::dbus::sync::Connection>>>,
}

impl GlobalShortcuts {
    pub fn new(
        sender: smithay::reexports::calloop::channel::Sender<Message>,
        sessions: Sessions,
    ) -> Self {
        Self {
            sender,
            sessions,
            infos: Arc::new(Mutex::new(HashMap::new())),
            connection: Arc::new(Mutex::new(None)),
        }
    }

    /// Remember the connection this object is served on, so a session left
    /// behind by a dead frontend can be taken off the bus as well as out of
    /// the table. Set once the portal object is actually on the bus.
    pub fn set_connection(&self, connection: crate::dbus::sync::Connection) {
        *crate::dbus_util::lock_unpoisoned(&self.connection) = Some(connection);
    }

    /// Drop every session a departed bus name created, and tell the
    /// compositor each one ended.
    ///
    /// The frontend is what calls `Close`, so a frontend that crashed never
    /// will: its chords would go on firing into a seat bus nobody is
    /// listening on, and the session objects would accumulate on the bus
    /// for as long as the compositor is up. Returns the paths taken down so
    /// the watcher can remove their objects from the bus.
    fn drop_owner(&self, name: &str) -> Vec<OwnedObjectPath> {
        let mut infos = crate::dbus_util::lock_unpoisoned(&self.infos);
        let dead: Vec<OwnedObjectPath> = infos
            .iter()
            .filter(|(_, info)| info.owner.as_deref() == Some(name))
            .map(|(path, _)| path.clone())
            .collect();
        for path in &dead {
            infos.remove(path);
        }
        drop(infos);
        for path in &dead {
            tracing::info!("shortcuts: {name} went away, closing session {path}");
            let _ = self.sender.send(Message::Close {
                session: path.clone(),
            });
        }
        dead
    }

    /// Which application a session belongs to, if this compositor has one.
    ///
    /// `None` for a handle nobody created — or one already closed, collected
    /// after its frontend departed, or replaced by a newer session. A
    /// `BindShortcuts` naming such a handle is refused before it reaches the
    /// compositor: without this check the empty default would grant chords
    /// to a session path nothing owns, which no `Close` will ever unregister
    /// because no session object was published for it, or the one there was
    /// has already come down.
    fn app_id_for(&self, session: &OwnedObjectPath) -> Option<String> {
        crate::dbus_util::lock_unpoisoned(&self.infos)
            .get(session)
            .map(|info| info.app_id.clone())
    }

    /// Insert a session into `infos` unless the table is already at
    /// [`MAX_SHORTCUT_SESSIONS`]. Replacing an existing path does not grow the
    /// table and is allowed even at the ceiling; returns `Ok(displaced)` on
    /// success or `Err(())` when full.
    fn register_session(&self, path: OwnedObjectPath, info: SessionInfo) -> Result<bool, ()> {
        let mut infos = crate::dbus_util::lock_unpoisoned(&self.infos);
        let replacing = infos.contains_key(&path);
        if !replacing && infos.len() >= MAX_SHORTCUT_SESSIONS {
            tracing::warn!(
                "shortcuts: refusing session {path} — {} sessions already exist, which is the ceiling",
                infos.len()
            );
            return Err(());
        }
        Ok(infos.insert(path, info).is_some())
    }

    fn called_by_frontend(&self, header: &zbus::message::Header<'_>) -> bool {
        called_by_frontend(&self.sessions, "global shortcuts", header)
    }

    /// Ask the compositor, and wait for it.
    async fn ask(
        &self,
        message: Message,
        reply: async_channel::Receiver<Result<Vec<Granted>, String>>,
    ) -> Result<Vec<Granted>, String> {
        self.sender
            .send(message)
            .map_err(|_| "the compositor is not listening".to_owned())?;
        reply
            .recv()
            .await
            .map_err(|_| "the compositor did not answer".to_owned())?
    }
}

/// What a granted list looks like on the wire: `a(sa{sv})`, the shortcut's own
/// id beside what it is and what fires it.
type Described = Vec<(String, HashMap<String, OwnedVariant>)>;

fn describe(shortcuts: &[Granted]) -> Described {
    shortcuts
        .iter()
        .map(|shortcut| (shortcut.id.clone(), shortcut.described()))
        .collect()
}

/// Keep a request down to [`MAX_SHORTCUTS_PER_PICKER`], returning how many were
/// dropped. The caller logs the count; nothing else needs to know.
fn cap_picker_shortcuts<T>(shortcuts: &mut Vec<T>) -> usize {
    let dropped = shortcuts.len().saturating_sub(MAX_SHORTCUTS_PER_PICKER);
    shortcuts.truncate(MAX_SHORTCUTS_PER_PICKER);
    dropped
}

#[zbus::interface(name = "org.freedesktop.impl.portal.GlobalShortcuts")]
impl GlobalShortcuts {
    #[zbus(property, name = "version")]
    fn version(&self) -> u32 {
        1
    }

    /// The application is starting a conversation.
    ///
    /// Nothing is granted here and nothing is asked: a session with no
    /// shortcuts bound to it is an application that has said hello, which is
    /// not a question anybody should be woken up for.
    async fn create_session(
        &self,
        _handle: ObjectPath<'_>,
        session_handle: ObjectPath<'_>,
        app_id: &str,
        _options: HashMap<String, OwnedVariant>,
        #[zbus(object_server)] server: &zbus::ObjectServer,
        #[zbus(header)] header: zbus::message::Header<'_>,
    ) -> (u32, HashMap<String, OwnedVariant>) {
        if !self.called_by_frontend(&header) {
            return (RESPONSE_FAILED, HashMap::new());
        }
        let path = OwnedObjectPath::from(session_handle);
        let owner = header.sender().map(|name| name.to_string());
        tracing::debug!("shortcuts: session {path} for {app_id:?}");
        // A handle coming back is a conversation being replaced, not resumed.
        // The displaced row dies here rather than silently: `insert` alone
        // would drop it with its chords still registered on the compositor,
        // firing for a session nobody holds. The old object also has to come
        // off the bus, so the new one can take the path — publishing over an
        // interface that is already there is quietly refused, and a `Close`
        // from the frontend would then be answered by the previous
        // conversation's object. Same shape as `screencast::portal`.
        let displaced = match self.register_session(
            path.clone(),
            SessionInfo {
                app_id: app_id.to_owned(),
                owner,
            },
        ) {
            Ok(displaced) => displaced,
            Err(()) => return (RESPONSE_FAILED, HashMap::new()),
        };
        if displaced {
            let _ = self.sender.send(Message::Close {
                session: path.clone(),
            });
            if let Err(e) = server.remove::<SessionObject, _>(&path).await {
                tracing::warn!("shortcuts: could not take a replaced session off the bus: {e}");
            }
        }

        let session = SessionObject {
            path: path.clone(),
            sender: self.sender.clone(),
            infos: self.infos.clone(),
            sessions: self.sessions.clone(),
        };
        if let Err(e) = server.at(&path, session).await {
            tracing::warn!("shortcuts: could not publish session {path}: {e}");
            crate::dbus_util::lock_unpoisoned(&self.infos).remove(&path);
            return (RESPONSE_FAILED, HashMap::new());
        }
        (RESPONSE_SUCCESS, HashMap::new())
    }

    /// The application is asking for these keys.
    ///
    /// The answer is the list it may actually have, which is what the
    /// interface requires: an application is told what it got rather than
    /// left to assume it got what it asked for.
    async fn bind_shortcuts(
        &self,
        _handle: ObjectPath<'_>,
        session_handle: ObjectPath<'_>,
        shortcuts: Vec<(String, HashMap<String, OwnedVariant>)>,
        _parent_window: &str,
        _options: HashMap<String, OwnedVariant>,
        #[zbus(header)] header: zbus::message::Header<'_>,
    ) -> (u32, HashMap<String, OwnedVariant>) {
        if !self.called_by_frontend(&header) {
            return (RESPONSE_FAILED, HashMap::new());
        }
        let session = OwnedObjectPath::from(session_handle);
        // A session this compositor never created — or already closed — has
        // nobody to grant to. The chords would sit in the key table under a
        // path no `Close` can reach, firing for a session object that is not
        // on the bus. Refused here, at the door, rather than answered with an
        // empty app id on the compositor thread.
        let Some(app_id) = self.app_id_for(&session) else {
            tracing::warn!("shortcuts: BindShortcuts for unknown session {session}");
            return (RESPONSE_FAILED, HashMap::new());
        };

        let mut requested: Vec<Requested> = shortcuts
            .iter()
            .map(|(id, options)| Requested {
                id: id.clone(),
                description: string(options, "description"),
                trigger: string(options, "preferred_trigger"),
            })
            .collect();
        let dropped = cap_picker_shortcuts(&mut requested);
        if dropped > 0 {
            tracing::warn!(
                "shortcuts: {app_id:?} asked for {} at once; only the first {MAX_SHORTCUTS_PER_PICKER} are considered",
                requested.len() + dropped
            );
        }

        let (reply, answer) = async_channel::bounded(1);
        let granted = self
            .ask(
                Message::Bind {
                    app_id,
                    session: session.clone(),
                    shortcuts: requested,
                    reply,
                },
                answer,
            )
            .await;

        match granted {
            Ok(granted) if granted.is_empty() => {
                // Nothing survived, which is a refusal rather than an empty
                // success: an application told it succeeded with no shortcuts
                // waits for keys that will never come.
                (RESPONSE_CANCELLED, HashMap::new())
            }
            Ok(granted) => {
                let results =
                    HashMap::from([("shortcuts".to_owned(), owned_shortcuts(describe(&granted)))]);
                (RESPONSE_SUCCESS, results)
            }
            Err(e) => {
                tracing::info!("shortcuts: refused — {e}");
                (RESPONSE_CANCELLED, HashMap::new())
            }
        }
    }

    /// What this session already holds.
    async fn list_shortcuts(
        &self,
        _handle: ObjectPath<'_>,
        session_handle: ObjectPath<'_>,
        #[zbus(header)] header: zbus::message::Header<'_>,
    ) -> (u32, HashMap<String, OwnedVariant>) {
        if !self.called_by_frontend(&header) {
            return (RESPONSE_FAILED, HashMap::new());
        }
        let session = OwnedObjectPath::from(session_handle);
        let (reply, answer) = async_channel::bounded(1);
        match self.ask(Message::List { session, reply }, answer).await {
            Ok(granted) => (
                RESPONSE_SUCCESS,
                HashMap::from([("shortcuts".to_owned(), owned_shortcuts(describe(&granted)))]),
            ),
            Err(e) => {
                tracing::debug!("shortcuts: nothing to list — {e}");
                (RESPONSE_FAILED, HashMap::new())
            }
        }
    }

    /// Declared for the introspection, and emitted from [`Signals`] where the
    /// key is actually pressed — the compositor thread knows, and this object
    /// is on the bus thread.
    #[zbus(signal)]
    async fn activated(
        emitter: &zbus::object_server::SignalEmitter<'_>,
        session_handle: ObjectPath<'_>,
        shortcut_id: &str,
        timestamp: u64,
        options: HashMap<String, Variant<'_>>,
    ) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn deactivated(
        emitter: &zbus::object_server::SignalEmitter<'_>,
        session_handle: ObjectPath<'_>,
        shortcut_id: &str,
        timestamp: u64,
        options: HashMap<String, Variant<'_>>,
    ) -> zbus::Result<()>;
}

fn owned_shortcuts(described: Described) -> OwnedVariant {
    crate::dbus_util::owned(described)
}

fn string(options: &HashMap<String, OwnedVariant>, key: &str) -> String {
    options
        .get(key)
        .and_then(|value| <&str>::try_from(value).ok())
        .unwrap_or_default()
        .to_owned()
}

/// The session object the frontend closes when the application is done.
struct SessionObject {
    path: OwnedObjectPath,
    sender: smithay::reexports::calloop::channel::Sender<Message>,
    infos: Arc<Mutex<HashMap<OwnedObjectPath, SessionInfo>>>,
    /// The session table, only to check who is closing. The session bus is
    /// reachable by every process in the session, and a peer that knows the
    /// path must not be able to revoke another application's shortcuts.
    sessions: Sessions,
}

#[zbus::interface(name = "org.freedesktop.impl.portal.Session")]
impl SessionObject {
    async fn close(
        &self,
        #[zbus(header)] header: zbus::message::Header<'_>,
        #[zbus(object_server)] server: &zbus::ObjectServer,
    ) {
        if !called_by_frontend(&self.sessions, "shortcuts session", &header) {
            return;
        }
        tracing::debug!("shortcuts: the frontend closed session {}", self.path);
        crate::dbus_util::lock_unpoisoned(&self.infos).remove(&self.path);
        let _ = self.sender.send(Message::Close {
            session: self.path.clone(),
        });
        if let Err(e) = server.remove::<SessionObject, _>(&self.path).await {
            tracing::warn!(
                "shortcuts: could not take session {} off the bus: {e}",
                self.path
            );
        }
    }

    #[zbus(property, name = "version")]
    fn version(&self) -> u32 {
        2
    }
}

/// Close every shortcuts session a frontend connection created, when that
/// connection goes.
///
/// The frontend is what calls `Close`, so a frontend that crashed never
/// will: its chords would go on being matched by the key path and firing
/// into a bus nobody is listening on, and the session objects would
/// accumulate on the bus for as long as the compositor is up. Same shape
/// as `screencast::portal::watch_frontend` and `inhibit::watch_owners`:
/// subscribe to `NameOwnerChanged` first, learn who has the well-known
/// name, then drop a session only when its owner loses its name with no
/// successor — a name that moved to a new owner is a service restarting,
/// not one that went away, and its current sessions' `Close` arrives by
/// the ordinary path once the new frontend is up.
pub fn watch_frontend_departures(shortcuts: GlobalShortcuts) {
    // A clone to keep the watcher, separate from the one the interface
    // keeps: the thread outlives this call, and so must the tables it
    // drops rows from.
    let watcher = shortcuts.clone();
    std::thread::Builder::new()
        .name("viewport-shortcuts-watch".to_owned())
        .spawn(move || {
            let Some(connection) = crate::dbus_util::lock_unpoisoned(&watcher.connection).clone()
            else {
                tracing::warn!("shortcuts: no portal connection to watch for departures on");
                return;
            };
            let proxy = match crate::dbus::sync::bus_proxy(&connection) {
                Ok(proxy) => proxy,
                Err(e) => {
                    tracing::warn!("shortcuts: could not watch for departures: {e}");
                    return;
                }
            };
            let changes = match crate::dbus::sync::block_on(proxy.receive_name_owner_changed()) {
                Ok(changes) => changes,
                Err(e) => {
                    tracing::warn!("shortcuts: could not watch for departures: {e}");
                    return;
                }
            };
            let mut changes = changes;

            while let Some(change) = crate::dbus::sync::next_signal(&mut changes) {
                let Ok(args) = change.args() else { continue };
                // A name that moved to a new owner is a service restarting,
                // not one that went away.
                if args.new_owner().is_some() {
                    continue;
                }
                let gone = args.name().to_string();
                // Only unique names create sessions here; a well-known
                // name leaving comes and goes all session and holds none.
                if !gone.starts_with(':') {
                    continue;
                }
                let dead = watcher.drop_owner(&gone);
                for path in dead {
                    if let Err(e) = connection
                        .object_server()
                        .remove_blocking::<SessionObject>(path.clone())
                    {
                        tracing::warn!(
                            "shortcuts: could not take abandoned session {path} off the bus: {e}"
                        );
                    }
                }
            }
        })
        .map(|_| ())
        .unwrap_or_else(|e| {
            tracing::warn!("shortcuts: could not start the departure watcher: {e}")
        });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn requested(id: &str, trigger: &str) -> Requested {
        Requested {
            id: id.to_owned(),
            description: "talk".to_owned(),
            trigger: trigger.to_owned(),
        }
    }

    /// The portal spells a chord in capitals and a config file spells it in
    /// the desktop's own words. Both have to end at the same key, and what is
    /// shown to the person answering is the second one — they are comparing it
    /// against a keyboard, not against a specification.
    #[test]
    fn a_portal_trigger_becomes_a_chord_this_desktop_spells() {
        let granted = Granted::from_request(&requested("talk", "LOGO+SHIFT+s"))
            .expect("a chord this keymap has");
        assert_eq!(granted.chord, "Mod4+Shift+s");
        assert!(granted.modifiers.logo && granted.modifiers.shift);
        assert_ne!(granted.keysym, 0);

        // SUPER and CTRL are the other spellings in the wild.
        let ctrl = Granted::from_request(&requested("stop", "CTRL+ALT+j")).expect("a chord");
        assert_eq!(ctrl.chord, "Ctrl+Alt+j");
    }

    /// A trigger that cannot be matched must not be granted. Agreeing to a
    /// chord that can never fire is agreeing to nothing while telling the
    /// application it has something.
    #[test]
    fn a_trigger_this_keymap_cannot_read_is_not_granted() {
        assert!(Granted::from_request(&requested("talk", "HYPER+q")).is_none());
        assert!(Granted::from_request(&requested("talk", "Mod4+NotAKey")).is_none());
        // "You choose" — which needs a shortcut editor to choose in.
        assert!(Granted::from_request(&requested("talk", "")).is_none());
    }

    /// A button is not a keyboard shortcut. `parse_chord` takes them because a
    /// config file may bind one, and a global shortcut that swallowed a click
    /// would take it from whatever window it landed on.
    #[test]
    fn a_mouse_button_is_not_a_global_shortcut() {
        assert!(Granted::from_request(&requested("talk", "Mod4+Mouse4")).is_none());
        assert!(Granted::from_request(&requested("talk", "Mod4+WheelUp")).is_none());
    }

    /// A grant is a key that fires without focus. If it can be printable on
    /// its own, an approved application can watch every character somebody
    /// types anywhere — so a printable key without Ctrl, Alt or Super is not
    /// a shortcut, it is a keylogger.
    #[test]
    fn a_modifierless_printable_key_is_not_a_global_shortcut() {
        assert!(Granted::from_request(&requested("watch", "a")).is_none());
        assert!(Granted::from_request(&requested("watch", "space")).is_none());
        assert!(Granted::from_request(&requested("watch", "KP_1")).is_none());
        // Shift changes which character comes out, not whether there is one.
        assert!(Granted::from_request(&requested("watch", "Shift+a")).is_none());
    }

    /// The same key with a command modifier is a chord: pressing it is a
    /// deliberate shortcut, not somebody typing into another window.
    #[test]
    fn a_printable_key_with_a_command_modifier_is_a_shortcut() {
        for chord in ["Ctrl+a", "Alt+a", "LOGO+a"] {
            assert!(
                Granted::from_request(&requested("talk", chord)).is_some(),
                "{chord}"
            );
        }
    }

    /// Keys that never type a character are safe without a modifier, and
    /// refusing them would take away the push-to-talk and media shortcuts this
    /// interface exists for.
    #[test]
    fn a_key_that_types_nothing_needs_no_modifier() {
        for chord in ["F1", "Left", "XF86AudioMute", "XF86AudioPlay"] {
            assert!(
                Granted::from_request(&requested("play", chord)).is_some(),
                "{chord}"
            );
        }
    }

    /// One request may not fill the picker. The extras are dropped, and the
    /// ones that remain are the first the application asked for, in order.
    #[test]
    fn one_request_cannot_fill_the_picker() {
        let mut shortcuts: Vec<Requested> = (0..MAX_SHORTCUTS_PER_PICKER + 7)
            .map(|i| requested(&format!("s{i}"), "F1"))
            .collect();
        assert_eq!(cap_picker_shortcuts(&mut shortcuts), 7);
        assert_eq!(shortcuts.len(), MAX_SHORTCUTS_PER_PICKER);
        assert_eq!(shortcuts.first().map(|s| s.id.as_str()), Some("s0"));
        let last = format!("s{}", MAX_SHORTCUTS_PER_PICKER - 1);
        assert_eq!(shortcuts.last().map(|s| s.id.as_str()), Some(last.as_str()));

        let mut exactly_a_full_picker: Vec<Requested> = (0..MAX_SHORTCUTS_PER_PICKER)
            .map(|i| requested(&format!("s{i}"), "F1"))
            .collect();
        assert_eq!(cap_picker_shortcuts(&mut exactly_a_full_picker), 0);
        assert_eq!(exactly_a_full_picker.len(), MAX_SHORTCUTS_PER_PICKER);
    }

    fn granted(id: &str, chord: &str) -> Granted {
        Granted {
            id: id.to_owned(),
            description: String::new(),
            chord: chord.to_owned(),
            modifiers: crate::binding::Modifiers::default(),
            keysym: 1,
        }
    }

    /// What was agreed to once is not asked about again — that is the whole
    /// point of writing it down, and the difference from a remote-desktop
    /// grant, which is never remembered.
    #[test]
    fn an_agreed_chord_is_not_asked_about_twice() {
        let mut store = Store::default();
        let shortcuts = [granted("talk", "Mod4+grave")];
        assert!(!store.covers("discord", &shortcuts));
        store.remember("discord", &shortcuts);
        assert!(store.covers("discord", &shortcuts));
        // And it is that application's agreement, not everybody's.
        assert!(!store.covers("obs", &shortcuts));
    }

    /// A changed chord, or an added shortcut, is a new question. Otherwise an
    /// application could move a granted shortcut onto a different key and keep
    /// the grant that was given for the old one.
    #[test]
    fn a_different_chord_is_a_new_question() {
        let mut store = Store::default();
        store.remember("discord", &[granted("talk", "Mod4+grave")]);
        assert!(!store.covers("discord", &[granted("talk", "Mod4+F1")]));
        assert!(!store.covers(
            "discord",
            &[granted("talk", "Mod4+grave"), granted("mute", "Mod4+m")]
        ));
    }

    /// A smaller request is a different agreement, not a subset of the old
    /// one. Otherwise dropping a shortcut would skip the dialogue, and adding
    /// it back later would silently reuse consent gathered for the larger set.
    #[test]
    fn a_removed_shortcut_is_a_new_question() {
        let mut store = Store::default();
        store.remember(
            "discord",
            &[granted("talk", "Mod4+grave"), granted("mute", "Mod4+m")],
        );
        assert!(!store.covers("discord", &[granted("talk", "Mod4+grave")]));
    }

    /// Approving a smaller list replaces what is remembered; merging it would
    /// leave the removed shortcut covered when the application asks again.
    #[test]
    fn approving_a_smaller_list_forgets_the_removed_grant() {
        let mut store = Store::default();
        store.remember(
            "discord",
            &[granted("talk", "Mod4+grave"), granted("mute", "Mod4+m")],
        );
        store.remember("discord", &[granted("talk", "Mod4+grave")]);
        assert!(store.covers("discord", &[granted("talk", "Mod4+grave")]));
        assert!(!store.covers("discord", &[granted("mute", "Mod4+m")]));
    }

    /// An application the frontend could not name is never written down: one
    /// empty key would pool every unidentifiable application into a single
    /// grant, and the first to ask would be agreeing for all of them.
    #[test]
    fn an_unnamed_application_is_never_remembered() {
        let mut store = Store::default();
        let shortcuts = [granted("talk", "Mod4+grave")];
        store.remember("", &shortcuts);
        assert!(!store.covers("", &shortcuts));
    }

    /// Nothing surviving a picker is no agreement: remembering an empty set
    /// would replace the application's earlier consent with nothing, so one
    /// session refused for a duplicate chord would revoke every other chord
    /// that application had been given.
    #[test]
    fn an_empty_grant_leaves_an_earlier_agreement_alone() {
        let mut store = Store::default();
        let shortcuts = [granted("talk", "Mod4+grave")];
        store.remember("discord", &shortcuts);
        store.remember("discord", &[]);
        assert!(store.covers("discord", &shortcuts));
    }

    /// The grant is written beside its file and renamed into place, so what is
    /// on disk is always a whole record — and nothing of the staging is left
    /// behind to be wondered about.
    #[test]
    fn a_save_lands_whole_with_nothing_left_over() {
        let dir = std::env::temp_dir().join(format!(
            "viewport-shortcuts-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).expect("a scratch directory");
        let path = dir.join("shortcuts.json");
        let mut store = Store::load(Some(path.clone()));
        store.remember("discord", &[granted("talk", "Mod4+grave")]);
        store.flush();

        let text = std::fs::read_to_string(&path).expect("the grant, written");
        assert!(text.contains("discord"), "what was agreed is in it");
        // No staging temp file left beside it.
        let leftover: Vec<_> = std::fs::read_dir(&dir)
            .expect("dir readable")
            .filter_map(Result::ok)
            .filter(|entry| entry.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(leftover.is_empty(), "no staging left: {leftover:?}");

        // And a second save replaces rather than collides with the first.
        store.remember("obs", &[granted("mute", "Mod4+m")]);
        store.flush();
        let text = std::fs::read_to_string(&path).expect("the grants, rewritten");
        assert!(text.contains("discord") && text.contains("obs"));

        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_dir(&dir);
    }

    #[test]
    fn temp_paths_are_unique_across_consecutive_saves() {
        let path = PathBuf::from("/tmp/viewport/shortcuts.json");
        let first = temp_path(&path);
        let second = temp_path(&path);
        assert_ne!(
            first, second,
            "consecutive saves must not share a temp name"
        );
        assert_eq!(first.parent(), path.parent());
        assert!(first.to_string_lossy().ends_with(".tmp"));
    }

    #[test]
    fn emit_with_timeout_returns_false_when_deadline_expires() {
        let ok = emit_with_timeout(
            std::time::Duration::from_secs(1),
            "Activated",
            "fast",
            || Ok(()),
        );
        assert!(ok);

        let timed_out = emit_with_timeout(
            std::time::Duration::from_millis(20),
            "Activated",
            "slow",
            || {
                std::thread::sleep(std::time::Duration::from_millis(200));
                Ok(())
            },
        );
        assert!(!timed_out, "a stalled emit must expire at the deadline");
    }

    #[test]
    fn sessions_are_capped_at_max_and_allow_replacement() {
        let (table, _receiver) = bus_table();
        for i in 0..MAX_SHORTCUT_SESSIONS {
            let res = table.register_session(
                session_path(&format!("s{i}")),
                SessionInfo {
                    app_id: "app".to_owned(),
                    owner: Some(":1.7".to_owned()),
                },
            );
            assert_eq!(res, Ok(false), "session {i} should fit");
        }
        // New session beyond the ceiling is refused.
        assert_eq!(
            table.register_session(
                session_path("overflow"),
                SessionInfo {
                    app_id: "app".to_owned(),
                    owner: Some(":1.7".to_owned()),
                },
            ),
            Err(())
        );
        assert_eq!(
            crate::dbus_util::lock_unpoisoned(&table.infos).len(),
            MAX_SHORTCUT_SESSIONS
        );
        // Replacing an existing session at the ceiling still succeeds.
        assert_eq!(
            table.register_session(
                session_path("s0"),
                SessionInfo {
                    app_id: "replaced".to_owned(),
                    owner: Some(":1.8".to_owned()),
                },
            ),
            Ok(true)
        );
        assert_eq!(
            table.app_id_for(&session_path("s0")).as_deref(),
            Some("replaced")
        );
        assert_eq!(
            crate::dbus_util::lock_unpoisoned(&table.infos).len(),
            MAX_SHORTCUT_SESSIONS
        );
    }

    /// A session path under the portal object. Path elements are
    /// `[A-Za-z0-9_]` only, so the names below cannot carry a hyphen.
    fn session_path(name: &str) -> OwnedObjectPath {
        OwnedObjectPath::try_from(format!("/org/freedesktop/portal/desktop/{name}").as_str())
            .expect("a session path")
    }

    fn bus_table() -> (
        GlobalShortcuts,
        smithay::reexports::calloop::channel::Channel<Message>,
    ) {
        let (sender, receiver) = smithay::reexports::calloop::channel::channel::<Message>();
        (
            GlobalShortcuts::new(sender, Arc::new(Mutex::new(Default::default()))),
            receiver,
        )
    }

    fn register(table: &GlobalShortcuts, name: &str, app_id: &str, owner: &str) {
        crate::dbus_util::lock_unpoisoned(&table.infos).insert(
            session_path(name),
            SessionInfo {
                app_id: app_id.to_owned(),
                owner: Some(owner.to_owned()),
            },
        );
    }

    /// A frontend that goes away takes every session it created with it:
    /// each is told to the compositor as closed and out of the bus table, so
    /// no chord goes on firing for a session nobody holds. Another
    /// frontend's sessions are untouched.
    #[test]
    fn a_departed_frontend_closes_its_sessions() {
        let (table, receiver) = bus_table();
        register(&table, "mine", "discord", ":1.7");
        register(&table, "also_mine", "obs", ":1.7");
        register(&table, "theirs", "firefox", ":1.9");

        let dead = table.drop_owner(":1.7");

        let mut closed: Vec<_> = dead.iter().map(|path| path.to_string()).collect();
        closed.sort();
        assert_eq!(
            closed,
            [
                "/org/freedesktop/portal/desktop/also_mine",
                "/org/freedesktop/portal/desktop/mine"
            ],
            "both of the departed frontend's sessions are dropped"
        );
        let infos = crate::dbus_util::lock_unpoisoned(&table.infos);
        assert_eq!(infos.len(), 1, "the other frontend's session survives");
        assert!(infos.contains_key(&session_path("theirs")));
        drop(infos);

        // And the compositor is told, once per dropped session.
        let mut messages = Vec::new();
        while let Ok(Message::Close { session }) = receiver.try_recv() {
            messages.push(session.to_string());
        }
        messages.sort();
        assert_eq!(messages, closed);
    }

    /// Dropping an owner nobody created a session under is a no-op: the
    /// watcher sees every departure on the bus, and most of them hold no
    /// shortcuts at all.
    #[test]
    fn a_departure_holding_no_sessions_closes_nothing() {
        let (table, _receiver) = bus_table();
        register(&table, "mine", "discord", ":1.7");
        assert!(table.drop_owner(":1.99").is_empty());
        assert_eq!(crate::dbus_util::lock_unpoisoned(&table.infos).len(), 1);
    }

    /// A session handle nobody created has no application, so a
    /// `BindShortcuts` naming it is refused rather than granted chords under
    /// an empty app id to a path no `Close` can ever unregister. Before this
    /// the lookup fell back to `""` and the bind went ahead: the chords sat
    /// in the table firing for a session object that was never published.
    #[test]
    fn a_session_nobody_created_has_no_application() {
        let (table, _receiver) = bus_table();
        assert_eq!(table.app_id_for(&session_path("never_created")), None);
    }

    /// Closing a session takes its application with it, so a late
    /// `BindShortcuts` on the same handle is refused too — the same hole,
    /// reached by the ordinary close path instead of a vanished frontend.
    #[test]
    fn a_closed_session_has_no_application_left() {
        let (table, _receiver) = bus_table();
        register(&table, "mine", "discord", ":1.7");
        assert_eq!(
            table.app_id_for(&session_path("mine")).as_deref(),
            Some("discord")
        );

        // The departing frontend's sessions are dropped from the table, which
        // is also what `SessionObject::close` does row by row.
        table.drop_owner(":1.7");

        assert_eq!(table.app_id_for(&session_path("mine")), None);
    }
}
