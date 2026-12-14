// SPDX-License-Identifier: GPL-3.0-or-later
//
// The saved layout. Ports src/session.c.
//
// Restarting the compositor kills every client with it, so nothing here
// preserves processes — it preserves *places*. The shell writes down its own
// tree with each window replaced by the application that was in it, and this
// hands the text back unread.
//
// Unread, but not unchecked. The layout model belongs to the shell, so
// nothing here parses it into its parts, but the header the restore path reads
// off the top level — a `version` of 1 — is the one thing every version of
// that format has in common and the one thing a half-finished write or a page
// that never built a layout cannot fake. Everything below that header,
// `workspaces` included, stays the shell's.
// [`check_layout`] is the boundary: a blob that is not one is never written
// over a good layout and is never handed back as one.
//
// A complete document can still be the wrong one: a page that lost track of
// its windows saves a layout with nothing in it, and that parses. So the
// layout a save replaces is also moved aside as the `.bak` beside it, one
// generation deep, and [`load_at`] falls back to it when the primary is not
// there or is not a layout — the last good arrangement is then recoverable
// even though nothing here could tell that the replacement was empty.
//
// The durable part does not happen on the calling thread. A save arrives
// inside a calloop dispatch — the thread that draws every frame — and a write
// and two `sync_all`s are milliseconds of one, once a second for as long as a
// window is being dragged. [`save`] checks what an answer needs and hands the
// blob to a writer thread; [`flush`] is what a process on its way out waits
// on. The shape scan stays on the caller because a refusal *is* the answer,
// and a save that cannot say why it was not written is the silent success the
// callers were fixed to stop accepting.

use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock};

#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _};

/// `$XDG_STATE_HOME/viewport/session-<display>.json`, falling back to
/// `~/.local/state/viewport/session-<display>.json`.
///
/// State rather than config: it is something the compositor writes, not
/// something the user edits.
///
/// One file per instance, keyed by `display` — the compositor's own Wayland
/// socket name. Two compositors of the same user share the state directory and
/// are told apart by nothing else, and one file between them is not a
/// last-writer-wins nuisance but a lost layout: the nested instance would
/// replace the desktop's arrangement with its own the first time one of its
/// windows moved, and each save's staging step would clear the other's staged
/// file from under it (see [`temp_path`]). [`file_name`] says what the name may
/// contain.
pub fn path(display: &OsStr) -> Option<PathBuf> {
    let dir = state_dir()?;
    Some(dir.join(file_name(display)))
}

/// `$XDG_STATE_HOME/viewport`, or `~/.local/state/viewport`, created if it is
/// missing.
fn state_dir() -> Option<PathBuf> {
    let dir = match std::env::var("XDG_STATE_HOME") {
        Ok(dir) if !dir.is_empty() => PathBuf::from(dir).join("viewport"),
        _ => PathBuf::from(std::env::var("HOME").ok()?).join(".local/state/viewport"),
    };

    if let Err(e) = create_state_dir(&dir) {
        tracing::error!(
            "cannot create {}: {e}; layout will not be remembered",
            dir.display()
        );
        return None;
    }
    Some(dir)
}

/// The name [`path`] stores the layout of the instance on `display` under.
///
/// `session-<display>.json`, with anything outside letters, digits, `-` and `_`
/// replaced by `_`. The name comes from the process's socket name, and one
/// containing `/` would otherwise put the file somewhere other than the state
/// directory — and a name of `.` or `..` is not a name either. An empty one is
/// spelled `unnamed` rather than dropped, so that no instance falls back to
/// sharing the file it was told to keep to itself.
fn file_name(display: &OsStr) -> OsString {
    let display = display.to_string_lossy();
    let mut key = String::with_capacity(display.len());
    for c in display.chars() {
        if c.is_ascii_alphanumeric() || matches!(c, '-' | '_') {
            key.push(c);
        } else {
            key.push('_');
        }
    }
    if key.is_empty() {
        key.push_str("unnamed");
    }
    OsString::from(format!("session-{key}.json"))
}

/// The largest layout that will be written to disk.
///
/// The string is built by the shell from window titles and application names.
/// State that outgrows this is not a layout, and an unbounded page-supplied
/// string written to the compositor's state directory is a way to fill it up.
/// Refusing is deliberate where truncating is not: half a JSON document is
/// not a layout either, and keeping the previous one is the better failure.
///
/// This is the state-file cap, not the wire cap. The shell sends the same blob
/// inside a JSON field, where every quote is escaped a second time, so a state
/// this size can be nearly twice that on the wire — past `framing::MAX_PENDING`,
/// where the control socket drops the client rather than the line. The shell
/// therefore measures the frame and refuses before sending it
/// (`data/shell/session.js`).
const MAX_SESSION_BYTES: usize = 1 << 20;

/// Create the state directory if it is missing, and with no group or other
/// access when this call is the one that creates it. A directory that already
/// exists is left exactly as it is.
fn create_state_dir(dir: &Path) -> std::io::Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    builder.mode(0o700);
    builder.create(dir)
}

/// The one layout version the shell restores: `data/shell/session.js` returns
/// from `restoreSessionImpl` unless the top-level `version` is this.
const LAYOUT_VERSION: u64 = 1;

/// Whether a blob is a layout the shell could restore.
///
/// Four refusals, and each one is a desktop that would otherwise come back
/// empty with the previous arrangement already overwritten:
///
///   * empty — a client that had nothing to say, or a page torn down before
///     it wrote anything. Not a layout, and writing it is a truncated file.
///   * not JSON — a write that was cut off halfway, a bit of hand editing
///     that went wrong, a disk that returned rubbish. `serde_json` rejects a
///     truncated document at the cut, which is exactly the check wanted.
///   * JSON that is not an object — `null`, `[]`, `"layout"`. The restore
///     path reads its header off the top level, so anything else is a
///     document from something that is not this format.
///   * an object without a top-level `version` of [`LAYOUT_VERSION`] — `{}`,
///     `{"probe":42}`, a `version` other than `1`, or one that is not an
///     integer. `data/shell/session.js` returns unless `version` is `1`, so
///     `session.save --state '{}'` — a page that serialised the wrong thing,
///     or a script — wrote over a good layout with a document the shell
///     restores as nothing: the file kept its bytes and the desktop came back
///     empty, which is the loss the two refusals above already exist to
///     prevent. `{}` in particular is the shape a client that never built a
///     layout sends.
///
/// What it does *not* do is look below the header. `workspaces` is the
/// shell's: it is not required here, and a blob whose workspace tree the shell
/// will not restore is refused when the shell reads the file back rather than
/// here. Keys this version has never heard of are the next version's, and they
/// survive a rewrite untouched because the bytes are written back exactly as
/// they arrived.
fn check_layout(state: &str) -> Result<(), String> {
    if state.trim().is_empty() {
        return Err("the state is empty".to_owned());
    }
    match serde_json::from_str::<LayoutObject>(state) {
        Ok(LayoutObject) => Ok(()),
        // `serde_json` tells "this parsed but is not what was asked for" apart
        // from "this is not JSON at all", and the two mean different things
        // here: the first is a document from something else, the second a
        // write that was cut off.
        Err(e) if e.classify() == serde_json::error::Category::Data => {
            Err(reason_without_position(&e))
        }
        Err(e) => Err(format!("the state is not complete JSON: {e}")),
    }
}

/// A blob that has to be one complete JSON object carrying the version the
/// restore path reads, checked without building one.
///
/// `serde_json::Value` allocates a node for every key and every nested value,
/// and the tree is made only to be dropped: the bytes are written back exactly
/// as they arrived. A layout is up to a megabyte of them and arrives about
/// once a second while a window is dragged, so this walks the same tokens as
/// `IgnoredAny` and keeps none of them.
///
/// What it does not give up is the check. `deserialize_map` is what makes a
/// `null`, an array or a bare string an error rather than an object with no
/// keys, and `from_str` still demands that nothing follows the object. The one
/// key the restore path reads is read here as it goes past — `version` has to
/// be [`LAYOUT_VERSION`] — because a document without that header is one
/// `data/shell/session.js` restores as nothing, and replacing a good layout
/// with it is the same loss as writing an empty blob. Every other key and
/// every value hauls past unchecked: the layout model, `workspaces` included,
/// is the shell's.
///
/// The nesting limit serde_json imposes goes with the tree: it exists to keep a
/// recursively dropped `Value` from overflowing a stack, and `IgnoredAny`
/// walks a value iteratively, so a document too deep for a reader is simply
/// read. Nothing on this side recurses over it; the shell bounds the walk
/// where it rebuilds the tree (`MAX_SESSION_NODES`, with the depth bound
/// derived from it).
struct LayoutObject;

impl<'de> serde::Deserialize<'de> for LayoutObject {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_map(LayoutVisitor)
    }
}

struct LayoutVisitor;

impl<'de> serde::de::Visitor<'de> for LayoutVisitor {
    type Value = LayoutObject;

    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("a JSON object")
    }

    fn visit_map<A: serde::de::MapAccess<'de>>(self, mut map: A) -> Result<LayoutObject, A::Error> {
        let mut version = false;
        // The key is the only thing copied out of the document, and only when
        // it needs unescaping; a value is read to its end — which is the
        // completeness this function is asked about — and thrown away.
        while let Some(key) = map.next_key::<std::borrow::Cow<'de, str>>()? {
            match key.as_ref() {
                "version" => {
                    if version {
                        return Err(serde::de::Error::custom(
                            "the state has a duplicate \"version\" key",
                        ));
                    }
                    version = true;
                    map.next_value::<LayoutVersion>()?;
                }
                // Keys this version has never heard of are the next version's,
                // and they survive a rewrite untouched because the bytes are
                // written back exactly as they arrived. `workspaces` is one of
                // them: its shape is the shell's, and the shell refuses a tree
                // it cannot restore when it reads the file back.
                _ => {
                    map.next_value::<serde::de::IgnoredAny>()?;
                }
            }
        }
        if !version {
            return Err(serde::de::Error::custom("the state has no version"));
        }
        Ok(LayoutObject)
    }
}

/// The `version` the restore path reads: an integer, and exactly
/// [`LAYOUT_VERSION`]. A `"1"` string, a `1.0` and a `2` are all refused here
/// rather than in `data/shell/session.js`, which returns on a version it does
/// not restore and leaves the desktop empty.
///
/// One contract for the header, enforced on both sides of the file: this
/// checker is what decides whether a blob may be *written*, and
/// `restoreSessionImpl` applies the same rule to what it reads back — an
/// integer `1` exactly, and no duplicate top-level `version` key (see
/// `topLevelKeyCounts` and `firstVersionToken` in `data/shell/session.js`).
/// `JSON.parse` itself is last-wins for duplicates and `1.0` parses to the
/// integer `1`, so without the explicit checks the same bytes could save on one
/// side and restore differently on the other. `workspaces` is the shell's on
/// both sides: this checker neither requires nor reads it, and the restore
/// refuses a document without a usable one because it takes its trees from
/// there.
struct LayoutVersion;

impl<'de> serde::Deserialize<'de> for LayoutVersion {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct VersionOnly;

        impl<'de> serde::de::Visitor<'de> for VersionOnly {
            type Value = LayoutVersion;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                write!(
                    f,
                    "a version of {LAYOUT_VERSION}, the only one the shell restores"
                )
            }

            fn visit_u64<E: serde::de::Error>(self, version: u64) -> Result<LayoutVersion, E> {
                if version == LAYOUT_VERSION {
                    Ok(LayoutVersion)
                } else {
                    Err(E::custom(format!(
                        "the state's version is not {LAYOUT_VERSION}, the only one the shell restores"
                    )))
                }
            }
        }

        deserializer.deserialize_any(VersionOnly)
    }
}

/// The reason a `Data` refusal carries, without `serde_json`'s
/// ` at line … column …` position.
///
/// The refusals here are about the document as a whole — a key it does not
/// have, a version that is not the one restored — and the position of the
/// brace that ended it is not part of the reason the caller is handed (which
/// goes back on the wire as the `error` answering `session.save`).
fn reason_without_position(error: &serde_json::Error) -> String {
    let message = error.to_string();
    match message.rfind(" at line ") {
        Some(at) => message[..at].to_owned(),
        None => message,
    }
}

/// Sweep the staging files a killed save left in `dir`.
///
/// [`temp_path`] names are per-process (`<file>.<pid>.tmp`) and the
/// [`unique_temp_path`] fallback is per-save (`<file>.tmp.<pid>.<serial>`),
/// so a save killed between staging and renaming leaves one behind forever:
/// the next process stages at its own pid's name and never reaches the dead
/// one's. One per crash, accumulating without bound. This pass runs on the
/// first save of a session (see [`sweep_session_temps_once`]) and removes
/// every regular file beside a session file whose name carries a pid other
/// than ours — the pid-name shape, and the unique-fallback shape with any
/// pid.
///
/// Anything that is not clearly a stage of ours is left alone: the session
/// files themselves, `.bak` backups, directories (the squatter case in
/// [`create_stage`]), symlinks, and names we cannot parse. Removing a file
/// is best effort; a failure is a litter problem, not a save failure.
fn sweep_session_temps(dir: &Path) {
    let our_pid = std::process::id().to_string();
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if !is_orphan_stage(&name, &our_pid) {
            continue;
        }
        let path = entry.path();
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if !meta.file_type().is_file() {
            continue;
        }
        let _ = std::fs::remove_file(&path);
    }
}

/// Whether `name` is a staging file ([`temp_path`] or [`unique_temp_path`])
/// left by a pid other than `our_pid`.
fn is_orphan_stage(name: &str, our_pid: &str) -> bool {
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    // `<session>.json.<pid>.tmp` — the per-process stage.
    if let Some(rest) = name.strip_suffix(".tmp") {
        if let Some((base, pid)) = rest.rsplit_once('.') {
            return pid != our_pid
                && digits(pid)
                && base.starts_with("session-")
                && base.ends_with(".json");
        }
        return false;
    }
    // `<session>.json.tmp.<pid>.<serial>` — the unique fallback.
    if let Some((base, mid)) = name.split_once(".tmp.") {
        if let Some((pid, serial)) = mid.split_once('.') {
            return pid != our_pid
                && digits(pid)
                && digits(serial)
                && !serial.contains('.')
                && base.starts_with("session-")
                && base.ends_with(".json");
        }
    }
    false
}

/// Sweep once per process, on the first save: the writer thread is started
/// by that save, and sweeping there races nothing of ours. A killed predecessor's
/// stages are then gone before they can accumulate a session's worth.
static SWEPT: std::sync::Once = std::sync::Once::new();

fn sweep_session_temps_once(dir: &Path) {
    SWEPT.call_once(|| sweep_session_temps(dir));
}

/// The name `state` is staged under before the rename: beside the session file
/// and named for this process.
///
/// Not one fixed `.tmp` for the whole machine. Staging starts by clearing
/// whatever is at the temp name, so a fixed one is a name every save shares:
/// a second instance's save would unlink the staged file of a save that had not
/// renamed it yet, and that save either fails outright at the rename or
/// publishes the other instance's bytes under its own name. Either way one of
/// the two layouts is silently lost. A name of this process's own cannot be
/// reached by another's staging step.
///
/// The cost is that a stage left by a *killed* save is no longer replaced by
/// the next save from a different process: that is one stale file per crash,
/// rename.
///
/// The pid is not quite a name nothing else can be sitting on, though: an entry
/// `remove_file` cannot clear — a directory parked there, say — keeps the
/// staging step from opening it. That is not a reason to stop saving for the
/// rest of the session, so [`create_stage`] falls back to
/// [`unique_temp_path`]. Within one process the writer thread below serialises
/// saves, so two of this process's own cannot stage at that name at once
/// either.
fn temp_path(path: &Path) -> PathBuf {
    temp_path_for(path, std::process::id())
}

/// [`temp_path`] for a named process, so the two-instance case can be exercised
/// without starting one.
fn temp_path_for(path: &Path, pid: u32) -> PathBuf {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(format!(".{pid}.tmp"));
    path.with_file_name(name)
}

/// A staging name nothing else can be holding, for when [`temp_path`] is in the
/// way.
///
/// [`temp_path`] already carries this process's pid, so no other instance's
/// staging step can reach it; the counter is what keeps a fallback stage from
/// colliding with one this process left earlier. A stage left at this name by a
/// killed save is not replaced by the next one the way the pid name's would be:
/// that is litter, once per crash, in exchange for a save that cannot be
/// stopped for the rest of the session by a single entry it does not own.
fn unique_temp_path(path: &Path) -> PathBuf {
    static SERIAL: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let serial = SERIAL.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(format!(".tmp.{}.{serial}", std::process::id()));
    path.with_file_name(name)
}

/// The name the layout a save is replacing is kept under, beside the primary.
///
/// One generation, not a history: the point is not to browse back through
/// sessions but to have the layout that was working this morning still on
/// disk after a save that was complete and wrong.
fn backup_path(path: &Path) -> PathBuf {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(".bak");
    path.with_file_name(name)
}

/// The save waiting to be written for each display file, and how far the
/// writer has got.
///
/// One slot per file rather than a queue: a layout is a snapshot of the whole
/// arrangement, so a save that arrives for a file while an older one for the
/// same file is being written replaces it — writing the older one first would
/// only delay the newest. A slot per *file* rather than one for the process,
/// because two displays save to two files and one display's unsaved layout
/// must not replace another's.
///
/// Only the newest blob is kept whole. The dedup is by digest — the `last`
/// entry is the `(len, hash)` of the blob handed over last, not the blob —
/// so a megabyte layout costs one copy in `newest`, not three, and identical
/// saves are recognised without retaining the bytes twice over.
#[derive(Default)]
struct Pending {
    /// The blob handed over last for each file, and the save number it was
    /// accepted as.
    newest: HashMap<PathBuf, (u64, String)>,
    /// Saves accepted, and never reset — the number a save is accepted as.
    submitted: u64,
    /// The digest of the blob handed over last for each file whether or not
    /// it has been written, so an identical one can be dropped instead of
    /// written again. A digest, not the blob: see the type comment.
    last: HashMap<PathBuf, (usize, u64)>,
    /// The save number accepted for each file, and the one the writer has
    /// finished with. `drain` waits until the second has caught up with the
    /// first: that is what "everything handed over is on the disk" means.
    accepted: HashMap<PathBuf, u64>,
    written: HashMap<PathBuf, u64>,
    /// Generations whose outcome is known and which nobody has to wait on
    /// any more.
    ///
    /// A save leaves the queue three ways: it is written, it fails, or a
    /// newer save for the same file replaces the blob before the writer takes
    /// it. The first and third are successes as far as the caller is
    /// concerned — the file holds a save at least as new as the one asked
    /// about — and the event loop only ever records who sent a save in order
    /// to answer a *failure* to them. This list is what tells it that record
    /// has nothing left to wait for, so the per-generation sender map stays
    /// bounded by the saves actually in flight. Drained by
    /// [`Writer::take_settled`].
    settled: Vec<u64>,
    /// Generations whose write failed and whose sender has not been answered
    /// yet: `(generation, path)`. The writer appends, [`Writer::take_failures`]
    /// drains. This is what lets a disk failure reach the `session.save`
    /// sender after `save` returned Ok (see [`save`]).
    failures: Vec<(u64, PathBuf)>,
    /// The newest generation reported written, and the newest reported
    /// failed, per file. [`flush_outcome`] reads these after a drain to say
    /// whether the save it is asked about reached the disk.
    landed: HashMap<PathBuf, u64>,
    failed: HashMap<PathBuf, u64>,
}

/// A digest of a blob, for the dedup above: the byte length and a FNV-1a
/// hash. Collision odds are beside the point — a collision here only skips
/// one redundant write, it never corrupts a layout.
fn blob_digest(state: &str) -> (usize, u64) {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &byte in state.as_bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    (state.len(), hash)
}

impl Pending {
    /// Whether every blob handed over has been dealt with.
    fn settled(&self) -> bool {
        self.accepted.iter().all(|(path, accepted)| {
            self.written
                .get(path)
                .is_some_and(|written| written >= accepted)
        })
    }
}

/// Whether the save accepted as `generation` for `path` landed, failed, or
/// is still in flight — or, for generation 0, was never submitted at all
/// (an identical blob deduped by [`Writer::submit`], whose landed-ness is
/// the last blob's, read by the caller through the same maps).
///
/// The rule is generation-ordered: the newest outcome at or after the
/// generation asked about decides. A landed save followed by a failed
/// newer one is reported failed — the file holds the landed bytes, which
/// are not the ones just asked about; a failed save followed by a landed
/// newer one is reported landed, because the file now holds a save at
/// least as new as the one asked about.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[allow(dead_code)]
enum FlushOutcome {
    Landed,
    Failed,
    Pending,
}

#[allow(dead_code)]
fn drain_outcome(
    landed: &HashMap<PathBuf, u64>,
    failed: &HashMap<PathBuf, u64>,
    path: &Path,
    generation: u64,
) -> FlushOutcome {
    let landed_at = landed.get(path).copied().unwrap_or(0);
    let failed_at = failed.get(path).copied().unwrap_or(0);
    if failed_at >= generation && failed_at > landed_at && generation > 0 {
        FlushOutcome::Failed
    } else if landed_at >= generation {
        FlushOutcome::Landed
    } else if generation == 0 {
        // Never submitted: nothing failed either, so there is nothing to
        // report — the identical blob already on its way (or on disk) is
        // the answer [`save`] gives for it.
        FlushOutcome::Landed
    } else {
        FlushOutcome::Pending
    }
}

/// The writer thread's queue, shared with the thread that saves.
#[derive(Default)]
struct Writer {
    pending: Mutex<Pending>,
    /// Signalled when a blob is handed over and when one has been dealt with.
    landed: Condvar,
    /// False when the thread could not be started, in which case the caller
    /// does the write itself rather than the layout being lost.
    threaded: bool,
}

impl Writer {
    /// Hand a layout over. Returns without touching the disk, and the
    /// generation it was accepted as — 0 when the blob is the same bytes as
    /// the last one handed over for this file and was deduped, so [`save`]
    /// can still answer for it (see [`flush_outcome`]) rather than the
    /// identical save vanishing silently.
    fn submit(&self, path: PathBuf, state: String) -> u64 {
        let mut pending = self.lock();
        if pending.last.get(&path) == Some(&blob_digest(&state)) {
            // The same arrangement as the last one handed over for this file:
            // saving it again would be the same bytes renamed onto the same
            // file, and the answer to "did anything move" is already in hand.
            return 0;
        }
        pending.submitted += 1;
        let generation = pending.submitted;
        pending.last.insert(path.clone(), blob_digest(&state));
        pending.accepted.insert(path.clone(), generation);
        if let Some((superseded, _)) = pending.newest.insert(path, (generation, state)) {
            // This blob replaces one the writer never took, so the older
            // save will never be written and never fail: its outcome is the
            // newer one's, and its generation is settled now. Without this
            // the sender recorded for it sat in the map for the life of the
            // process.
            pending.settled.push(superseded);
        }
        drop(pending);
        self.landed.notify_all();
        generation
    }

    /// The next layout to write — the oldest handed over — waiting until there
    /// is one.
    ///
    /// Oldest rather than whichever comes first: a newer save for a file may
    /// have replaced an older pending one while the writer was busy, and
    /// taking them in the order they were accepted keeps `finished`'s
    /// bookkeeping moving forwards.
    fn take(&self) -> (u64, PathBuf, String) {
        let mut pending = self.lock();
        loop {
            let oldest = pending
                .newest
                .iter()
                .min_by_key(|(_, (generation, _))| *generation)
                .map(|(path, _)| path.clone());
            if let Some(path) = oldest {
                if let Some((generation, state)) = pending.newest.remove(&path) {
                    return (generation, path, state);
                }
            }
            pending = self.wait(pending);
        }
    }

    /// Record how one save fared.
    ///
    /// A save that did not reach the disk is not what is on disk, so it stops
    /// being the blob "nothing has changed" is measured against, and the next
    /// identical one is written instead of skipped.
    fn finished(&self, generation: u64, path: &Path, state: &str, written: bool) {
        let mut pending = self.lock();
        if !written && pending.last.get(path) == Some(&blob_digest(state)) {
            pending.last.remove(path);
        }
        pending.written.insert(path.to_path_buf(), generation);
        if written {
            let landed = pending.landed.entry(path.to_path_buf()).or_insert(0);
            *landed = (*landed).max(generation);
        } else {
            let failed = pending.failed.entry(path.to_path_buf()).or_insert(0);
            *failed = (*failed).max(generation);
            pending.failures.push((generation, path.to_path_buf()));
        }
        // Either way this generation is done: landed, or failed and waiting
        // to be answered through `take_failures`. The event loop drops the
        // sender it recorded for it from here (see `take_settled`).
        pending.settled.push(generation);
        drop(pending);
        self.landed.notify_all();
    }

    /// The failed saves nobody has answered yet, clearing the list.
    fn take_failures(&self) -> Vec<(u64, PathBuf)> {
        let mut pending = self.lock();
        std::mem::take(&mut pending.failures)
    }

    /// The generations whose outcome became known since the last call,
    /// clearing the list.
    ///
    /// A generation here is one the file either holds bytes at least as new
    /// as, or whose failure is in [`Writer::take_failures`]. Nothing is still
    /// waiting on it, so the record of who sent it can go.
    fn take_settled(&self) -> Vec<u64> {
        let mut pending = self.lock();
        std::mem::take(&mut pending.settled)
    }

    /// Wait until everything handed over has been written — or give up
    /// returning if the writer thread has died, in which case the pending
    /// blobs are written inline by the caller ([`flush`]) rather than
    /// waiting for a `finished` that will never arrive.
    fn drain(&self) {
        let mut pending = self.lock();
        while !pending.settled() {
            if writer_thread_dead() {
                return;
            }
            pending = self.wait(pending);
        }
    }

    /// Write everything still pending, on this thread, and record each
    /// outcome. For [`flush`] when the writer thread is gone (see
    /// [`Writer::drain`]): the blobs were handed over and accepted, so they
    /// are this process's to land, here, rather than lost with the thread.
    fn drain_inline(&self) {
        loop {
            let mut pending = self.lock();
            let oldest = pending
                .newest
                .iter()
                .min_by_key(|(_, (generation, _))| *generation)
                .map(|(path, _)| path.clone());
            let Some(path) = oldest else {
                return;
            };
            let Some((generation, state)) = pending.newest.remove(&path) else {
                return;
            };
            drop(pending);
            let written = write(&path, &state);
            self.finished(generation, &path, &state, written);
        }
    }

    /// [`Pending`]'s landed/failed maps, for [`flush_outcome`].
    #[allow(dead_code)]
    fn outcomes(&self) -> (HashMap<PathBuf, u64>, HashMap<PathBuf, u64>) {
        let pending = self.lock();
        (pending.landed.clone(), pending.failed.clone())
    }

    /// How many saves have been handed over — for the tests that watch the
    /// queue rather than the disk.
    #[cfg(test)]
    fn accepted(&self) -> u64 {
        self.lock().submitted
    }

    /// Everything handed over, one at a time, for as long as the process
    /// lives.
    ///
    /// Serialised on purpose. The temp name is this process's own, so another
    /// instance cannot stage over it, but every save of *this* process shares
    /// it: two at once and one save's rename would land on the other's
    /// half-written temp. One thread also makes the blob handed over last for
    /// a file the one written last.
    ///
    /// A panic in one write must not end the thread: the `JoinHandle` is
    /// discarded at spawn, so a dead thread leaves `drain` waiting for a
    /// `finished` that will never come — at `session.query`, on the frame
    /// loop, which is a frozen compositor. The write runs under
    /// `catch_unwind` and a panic is recorded as a failed save; the loop
    /// carries on rather than wedging every later flush.
    fn run(&self) {
        loop {
            let (generation, path, state) = self.take();
            let outcome =
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| write(&path, &state)));
            let written = match outcome {
                Ok(written) => written,
                Err(_) => {
                    tracing::error!(
                        "the session writer panicked writing {}; recording the save as failed",
                        path.display()
                    );
                    false
                }
            };
            self.finished(generation, &path, &state, written);
        }
    }

    fn lock(&self) -> MutexGuard<'_, Pending> {
        // Only field moves happen under this lock, so a poisoned one means a
        // panic elsewhere rather than a queue that cannot be trusted — and
        // losing the arrangement is the worse of the two.
        self.pending
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn wait<'a>(&self, pending: MutexGuard<'a, Pending>) -> MutexGuard<'a, Pending> {
        self.landed
            .wait(pending)
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

/// The writer, started by the first save.
static WRITER: OnceLock<Arc<Writer>> = OnceLock::new();

/// The writer thread's handle, kept so [`Writer::drain`] can tell a dead
/// writer (a panic the per-write `catch_unwind` did not cover, e.g. in
/// `take`) from a busy one, instead of waiting for a `finished` that will
/// never come.
static WRITER_HANDLE: OnceLock<std::thread::JoinHandle<()>> = OnceLock::new();

fn writer_thread_dead() -> bool {
    WRITER_HANDLE
        .get()
        .is_some_and(|handle| handle.is_finished())
}

fn writer() -> &'static Arc<Writer> {
    WRITER.get_or_init(|| {
        let writer = Arc::new(Writer {
            threaded: true,
            ..Writer::default()
        });
        let thread = Arc::clone(&writer);
        match std::thread::Builder::new()
            .name("session-writer".to_owned())
            .spawn(move || thread.run())
        {
            Ok(handle) => {
                // The handle is kept in a static so a dead writer is visible:
                // `run` catches panics per write, but a panic in `take` (the
                // queue itself) would still end the thread, and an unjoined,
                // uninspected handle leaves `drain` waiting forever. Keeping
                // it lets `flush` notice (`JoinHandle::is_finished`) and fall
                // back to writing inline rather than wedging (see `run`).
                if WRITER_HANDLE.set(handle).is_err() {
                    // Already set — only reachable if writer() raced itself,
                    // which OnceLock prevents. Ignore.
                }
                writer
            }
            // A compositor that cannot start a thread still has to remember
            // where its windows were, so the loop thread takes the write back
            // rather than the layout being dropped.
            Err(e) => {
                tracing::error!(
                    "cannot start the session writer: {e}; layouts are written on the event loop"
                );
                Arc::new(Writer::default())
            }
        }
    })
}

/// Put one layout on disk at `path`; whether it landed.
///
/// The log line is folded here rather than in [`save`]: the write is on this
/// thread, so this is where a state directory that refuses every write would
/// otherwise turn one fault into a line a second, and where a save that *does*
/// land is the one that re-opens the gate for the next real failure
/// ([`report_save_failure`]).
fn write(path: &Path, state: &str) -> bool {
    match save_at(path, state) {
        Ok(()) => {
            // A save that worked clears the gate: nothing is being folded any
            // more, so the next failure is worth a line of its own rather than
            // being charged to a window that ended on the previous fault.
            *SAVE_FAILURE_LOG.lock().unwrap_or_else(|e| e.into_inner()) = None;
            true
        }
        Err(e) => {
            report_save_failure(path, &e);
            false
        }
    }
}

/// Save the layout for `display`, or say why it was not written.
///
/// The reason goes back to the caller as well as to the log: `session.save`
/// answers a refusal with an `error` event, and silence is the one answer it
/// cannot give — the CLI sends a no-reply message behind a barrier and reads
/// the barrier's arrival as success, so a silent refusal is reported as a save
/// that landed while the file still holds the previous layout.
///
/// The durable half does not happen here. What stays on this thread is what an
/// answer needs and nothing that waits on a disk: the byte cap, which is a
/// length, and the shape scan, whose verdict *is* the reply. The staged temp,
/// the write and the two `sync_all`s go to the writer thread, which is where
/// the milliseconds are; [`flush`] is what waits for the ones in flight.
///
/// A write that fails on the writer thread is therefore not known here —
/// returning Ok before any I/O covered ENOSPC/EACCES with silence, and the
/// `msg` barrier read it as a landed save. The failure is reported through
/// [`take_failures`]: the writer records it, and the event loop answers the
/// save's sender (see `apply`'s `SessionSave` and the poll that drains
/// [`take_failures`]) — one `error` event per failed save, to the client
/// that sent it. [`flush_outcome`] is the synchronous form for a caller
/// that has just waited ([`flush`]): landed, failed, or still in flight.
///
/// The log line for a write that fails is folded at the other end
/// ([`write`]): a state directory that refuses the write turns every layout
/// change into a failure, so only the first one in each
/// [`SAVE_FAILURE_LOG_REPEAT`] window is written down, with the ones held back
/// counted into the next line that goes out. Refusals decided here — the cap,
/// the shape — are answered to the caller every time; nothing is folded away
/// from it.
#[allow(dead_code)]
pub fn save(display: &OsStr, state: &str) -> Result<(), String> {
    save_with_generation(display, state).map(|_| ())
}

/// [`save`], also returning the generation the blob was accepted as (0 when
/// an identical blob was deduped — see [`Writer::submit`]). The synchronous
/// refusals are the same; the asynchronous write's fate is reported through
/// [`take_failures`] / [`flush_outcome`], keyed by this generation.
#[allow(dead_code)]
pub fn save_with_generation(display: &OsStr, state: &str) -> Result<u64, String> {
    if state.len() > MAX_SESSION_BYTES {
        tracing::warn!(
            "refusing to save a {} byte layout to session state (limit {MAX_SESSION_BYTES} bytes)",
            state.len()
        );
        return Err(format!(
            "the state is {} bytes, past the {MAX_SESSION_BYTES} byte limit",
            state.len()
        ));
    }
    let Some(path) = path(display) else {
        return Err("there is no session-state directory to write to".to_owned());
    };
    // One housekeeping pass per process, on the first save: clear the
    // staging files a killed predecessor left behind (see
    // [`sweep_session_temps`]).
    if let Some(dir) = path.parent() {
        sweep_session_temps_once(dir);
    }
    // The shape is checked here rather than only on the writer thread because
    // its verdict is the answer that goes back on the wire: a document that
    // is not a layout has to be refused to the sender, and a reply that waited
    // for a thread would race the failure it is meant to report. It is a scan
    // with nothing allocated (see [`LayoutObject`]), not the disk work.
    if let Err(reason) = check_layout(state) {
        tracing::warn!("refusing to save a layout that is not one: {reason}");
        return Err(reason);
    }
    let writer = writer();
    if writer.threaded {
        // The generation is the save's name for the outcome channel: the
        // writer reports a failure through [`take_failures`], and the event
        // loop answers the sender from there — see [`save`]'s doc. A deduped
        // (identical) blob returns 0 and is answered by the earlier save's
        // outcome, which is the same bytes.
        return Ok(writer.submit(path, state.to_owned()));
    }
    // No thread to hand it to: the loop thread waits for the write rather
    // than the layout being lost, and says why like any other refusal.
    if write(&path, state) {
        return Ok(0);
    }
    Err("the layout could not be written".to_owned())
}

/// Wait until every layout handed to [`save`] is on the disk.
///
/// [`save`] returns before the write happens, which is the point of it, so a
/// process on its way out has to wait for the last one or the arrangement it
/// just wrote dies with it — the shell's own flush before a quit is a save
/// like any other. Called once the event loop has stopped, where blocking
/// costs nothing.
pub fn flush() {
    if let Some(writer) = WRITER.get() {
        if writer.threaded {
            writer.drain();
            if writer_thread_dead() {
                // The writer thread went away mid-drain: whatever is still
                // pending was accepted and never written. Land it here
                // rather than lose it (see `Writer::drain`).
                writer.drain_inline();
            }
        }
    }
}

/// The saves whose write failed since the last call, as `(generation, path)`.
/// The event loop drains this on its tick and answers each sender with an
/// `error` (see [`save`]'s doc).
pub fn take_failures() -> Vec<(u64, PathBuf)> {
    match WRITER.get() {
        Some(writer) if writer.threaded => writer.take_failures(),
        _ => Vec::new(),
    }
}

/// The save generations whose outcome became known since the last call:
/// written, failed, or superseded by a newer save for the same file.
///
/// The caller records who sent each save only so an asynchronous failure can
/// be answered to them ([`take_failures`]); a generation listed here has no
/// failure left to answer — its bytes are on the disk, a newer save for the
/// same file is, or it is in the failure list above — so the record can be
/// dropped. Without this the map grew by one entry per accepted save for the
/// life of the process, since only the failure path removed one.
pub fn take_settled_generations() -> Vec<u64> {
    match WRITER.get() {
        Some(writer) if writer.threaded => writer.take_settled(),
        _ => Vec::new(),
    }
}

/// Whether the save accepted as `generation` for `display` landed: the
/// synchronous answer [`save`] cannot give, for a caller that has waited
/// ([`flush`]). `Pending` at generation 0 is the deduped identical blob,
/// answered by the earlier save's outcome — Landed here, since nothing
/// failed.
#[allow(dead_code)]
pub fn flush_outcome(display: &OsStr, generation: u64) -> Result<(), String> {
    let Some(path) = path(display) else {
        return Err("there is no session-state directory to write to".to_owned());
    };
    let Some(writer) = WRITER.get() else {
        return Ok(());
    };
    if !writer.threaded {
        return Ok(());
    }
    let (landed, failed) = writer.outcomes();
    match drain_outcome(&landed, &failed, &path, generation) {
        FlushOutcome::Landed => Ok(()),
        FlushOutcome::Failed => Err("the layout could not be written to disk".to_owned()),
        FlushOutcome::Pending => Err("the layout has not been written yet".to_owned()),
    }
}

/// How often a save that keeps failing is allowed to say so.
///
/// The shell asks for a save whenever the layout settles and again when it
/// flushes, so a state directory that will not take the write turns one fault
/// into a line every second or so for the rest of the session — and a log like
/// that hides every other fault in it. The first failure is always reported;
/// the ones inside the window after it are counted and named in the next line
/// that does go out.
const SAVE_FAILURE_LOG_REPEAT: std::time::Duration = std::time::Duration::from_secs(60);

/// [`SAVE_FAILURE_LOG_REPEAT`]'s bookkeeping: when a failure was last
/// reported, and how many have been held back since.
static SAVE_FAILURE_LOG: std::sync::Mutex<Option<(std::time::Instant, u32)>> =
    std::sync::Mutex::new(None);

/// Report a failed save, unless one was reported too recently.
fn report_save_failure(path: &Path, error: &std::io::Error) {
    let mut gate = SAVE_FAILURE_LOG.lock().unwrap_or_else(|e| e.into_inner());
    let Some(folded) = fold_save_failure(&mut gate, std::time::Instant::now()) else {
        return;
    };
    drop(gate);

    if folded == 0 {
        tracing::error!(
            "saving layout to {}: {error}; the previous layout is kept",
            path.display()
        );
    } else {
        // The folded count is the point of the delay: the line says the fault
        // is still there, and how many times it has been seen since the last
        // one that was written down.
        tracing::error!(
            "saving layout to {}: {error}; the previous layout is kept \
             ({folded} more failures since the last line)",
            path.display()
        );
    }
}

/// Whether this failure gets a line, and how many earlier ones folded into it.
///
/// `None` means the previous line is still recent enough to stand for this
/// one. Split out from the statics above — and given the clock rather than
/// reading it — so the rule can be tested without sleeping through its window.
fn fold_save_failure(
    gate: &mut Option<(std::time::Instant, u32)>,
    now: std::time::Instant,
) -> Option<u32> {
    match *gate {
        None => {
            *gate = Some((now, 0));
            Some(0)
        }
        Some((last, folded)) if now.saturating_duration_since(last) < SAVE_FAILURE_LOG_REPEAT => {
            *gate = Some((last, folded.saturating_add(1)));
            None
        }
        Some((_, folded)) => {
            *gate = Some((now, 0));
            Some(folded)
        }
    }
}

/// Validate `state` and write it to `path`, replacing whatever was there or
/// keeping it.
///
/// The bound is restated here rather than only in [`save`]: this is the layer
/// that touches the disk, and a second caller (a test, a future path) must not
/// be able to write an unbounded page-supplied string past it. The shape is
/// checked here for the same reason — an empty or truncated blob is not a
/// layout, and the file it would replace is the last good one.
///
/// The state is staged beside the file and renamed over it, rather than
/// written in place. `fs::write` truncates first, so a crash or a full disk
/// between that and the last byte destroys the last good layout in the act of
/// saving a bad one — which is exactly when the old layout is most wanted. A
/// rename within a directory is atomic, so `path` is always either the old
/// layout or the new one, never half of each, and a save that fails part way
/// leaves the previous one in place.
fn save_at(path: &Path, state: &str) -> std::io::Result<()> {
    if state.len() > MAX_SESSION_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "larger than the session-state cap",
        ));
    }
    check_layout(state)
        .map_err(|reason| std::io::Error::new(std::io::ErrorKind::InvalidInput, reason))?;

    // A directory, a FIFO or a symbolic link where the file should be does not
    // get replaced. `load` already refuses to follow a link at this path, so
    // replacing one here would be the same decision made the other way round:
    // a `session.json` some dotfile manager owns would be quietly turned into
    // a compositor-owned regular file the first time a window moved. Refusing
    // is the direction that loses nothing.
    match std::fs::symlink_metadata(path) {
        Ok(meta) if !meta.file_type().is_file() => {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "refusing to replace something that is not a regular file",
            ));
        }
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }

    publish(path, |file| {
        use std::io::Write as _;
        file.write_all(state.as_bytes())
    })
}

/// Stage `fill`'s output at a temp name and rename it into place, cleaning the
/// temp up on any failure so a half-layout is never left in the state
/// directory for the next save to wonder about.
///
/// The layout being replaced is moved to [`backup_path`] first, and only once
/// the new one has been written out in full. A save that fails while staging
/// therefore still touches nothing, while a save that *succeeds* leaves the
/// previous layout one rename away from being restored — which is the only
/// recourse there is when the new blob is a complete document describing an
/// empty desktop.
fn publish(
    path: &Path,
    fill: impl FnOnce(&mut std::fs::File) -> std::io::Result<()>,
) -> std::io::Result<()> {
    let (temp, file) = create_stage(path)?;
    let staged = write_durable(&temp, file, fill)
        .and_then(|()| keep_previous(path))
        .and_then(|()| std::fs::rename(&temp, path));
    if staged.is_err() {
        let _ = std::fs::remove_file(&temp);
    } else {
        sync_parent(path);
    }
    staged
}

/// Open the staging file at the temp name, falling back to a unique name when
/// that one is taken by something this save cannot clear.
///
/// [`temp_path`] is tried first because it is the name a stage left by a killed
/// save can be found and replaced at. It is a single entry, though, and the
/// cleanup is `remove_file`, which cannot clear a directory and which has no
/// business deleting a tree the compositor did not create. A directory parked
/// there — an interrupted save, a `mkdir` at the wrong moment, an archive
/// unpacked into the state directory — used to fail every later save for the
/// rest of the session, once a second, with the layout never written again. So
/// an entry in the way is left exactly as it is and the save goes to a name
/// nothing can be holding: losing the replaceability of one entry is a far
/// smaller thing than losing the save.
fn create_stage(path: &Path) -> std::io::Result<(PathBuf, std::fs::File)> {
    let temp = temp_path(path);
    let occupied = match create_new(&temp) {
        Ok(file) => return Ok((temp, file)),
        Err(e) => e,
    };
    let unique = unique_temp_path(path);
    match create_new(&unique) {
        Ok(file) => Ok((unique, file)),
        // The fixed name's error is the one worth reporting: it is the name
        // the next save will reach for first too.
        Err(_) => Err(occupied),
    }
}

/// Move the layout at `path` aside to [`backup_path`], if there is one.
///
/// A rename rather than a copy: it is atomic and costs no bytes, and if the
/// process dies before the replacement lands the only copy on disk is a
/// complete previous layout under a name [`load_at`] falls back to, rather
/// than no layout at all.
///
/// Anything that is not a regular file is left for the rename below to refuse:
/// [`save_at`] has already turned away a directory or a symlink here, and a
/// second opinion in this direction would only move a link's *name* around.
fn keep_previous(path: &Path) -> std::io::Result<()> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_file() => std::fs::rename(path, backup_path(path)),
        Ok(_) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

/// Sync the directory holding `path`, best effort.
///
/// ext4 and its kin journal metadata on their own schedule, and the parent's
/// entry is the part that says a name exists at all — without this a rename
/// that returned successfully can be undone by a power cut.
fn sync_parent(path: &Path) {
    if let Some(dir) = path.parent() {
        if let Ok(dir) = std::fs::File::open(dir) {
            let _ = dir.sync_all();
        }
    }
}

/// Create `path` fresh, failing rather than truncating if it is there.
///
/// Fail-if-exists rather than truncate: a temp left by a save that died
/// mid-write is removed and replaced rather than appended into. The removal is
/// best effort on purpose — an entry `remove_file` will not clear has to show
/// up as "this name is taken" at the `create_new`, which is what sends
/// [`create_stage`] to the unique name, rather than as an error of its own.
fn create_new(path: &Path) -> std::io::Result<std::fs::File> {
    let _ = std::fs::remove_file(path);
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    options.mode(0o600);
    options.open(path)
}

/// Fill the staged file, all the way out to the disk.
///
/// `sync_all` before the rename is what makes the rename worth anything —
/// rename(2) orders the name change against this process's writes, but without
/// the sync the data can still be in page cache when it lands, so a power cut
/// after a *successful* save could leave the layout file renaming onto nothing.
///
/// `fill` is where the caller's bytes go; it is split out so the write itself
/// can be made to fail part way in a test, which is the case the rename
/// discipline exists for.
fn write_durable(
    temp: &Path,
    mut file: std::fs::File,
    fill: impl FnOnce(&mut std::fs::File) -> std::io::Result<()>,
) -> std::io::Result<()> {
    fill(&mut file)?;
    file.sync_all()?;
    drop(file);
    // And the directory entry too, so the staged name is on disk before the
    // rename into place is attempted.
    sync_parent(temp);
    Ok(())
}

/// The stored layout, or an empty string when there is none.
///
/// A missing file is the ordinary first-run case, and said at debug for that
/// reason. Anything else — permissions, a directory that is not a directory,
/// a read that failed halfway — is said at warn with the error, because a
/// layout that exists but cannot be read is not the same as a layout that
/// does not, and the difference is invisible in a screenshot. Either way the
/// compositor comes up with an empty layout rather than failing: a broken
/// save is not worth a desktop that does not start.
///
/// Read at most [`MAX_SESSION_BYTES`] from a regular file, without following
/// a symlink at the final component.
///
/// The state directory is private, but the file inside it is still something
/// another process of the same user could replace with a symlink, a FIFO, or
/// an enormous file; a read that follows one is a way to block or exhaust the
/// compositor at startup. `load` only ever wants a layout, so anything that
/// is not one is treated as "no saved layout".
fn read_bounded(path: &Path) -> std::io::Result<String> {
    use std::io::Read as _;

    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    // O_NONBLOCK so a FIFO at this path returns from open() instead of
    // blocking a thread before the regular-file check can refuse it.
    options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    let file = options.open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "not a regular file",
        ));
    }
    if metadata.len() > MAX_SESSION_BYTES as u64 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "larger than the session-state cap",
        ));
    }
    let mut text = String::new();
    file.take(MAX_SESSION_BYTES as u64 + 1)
        .read_to_string(&mut text)?;
    if text.len() > MAX_SESSION_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "larger than the session-state cap",
        ));
    }
    Ok(text)
}

pub fn load(display: &OsStr) -> String {
    let Some(path) = path(display) else {
        return String::new();
    };
    load_at(&path)
}

/// The stored layout at an explicit path, or an empty string when there is not
/// a usable one.
///
/// Split from [`load`] so the startup read can be exercised against a file the
/// test made rather than the user's real state directory.
///
/// The primary is read first, and [`backup_path`] second. The fallback is what
/// makes a save that replaced a good layout with a complete but useless one
/// survivable: the compositor cannot tell that the new blob describes an empty
/// desktop — it is a valid document from this format's point of view — but the
/// document it replaced is still on disk, and a desktop that comes back with
/// the windows it had a moment ago is the better failure. It also covers the
/// case the two renames in [`publish`] leave open: a crash between them leaves
/// no primary at all and a complete backup.
///
/// A stored blob that fails [`check_layout`] is ignored rather than returned:
/// it is not something the shell can restore, and handing it back would make
/// the compositor's log claim a restore that did not happen. The files are left
/// where they are, because a corrupt layout is the one piece of evidence for
/// why the desktop came back empty.
fn load_at(path: &Path) -> String {
    match stored_at(path) {
        Stored::Layout(contents) => {
            tracing::info!("restoring layout from {}", path.display());
            return contents;
        }
        Stored::Missing => tracing::debug!("no saved layout at {}", path.display()),
        Stored::Unusable(reason) => {
            tracing::warn!("ignoring the saved layout at {}: {reason}", path.display());
        }
    }

    let backup = backup_path(path);
    match stored_at(&backup) {
        Stored::Layout(contents) => {
            tracing::warn!("restoring the previous layout from {}", backup.display());
            contents
        }
        // No backup is not news: a first run has neither file.
        Stored::Missing => String::new(),
        Stored::Unusable(reason) => {
            tracing::warn!(
                "ignoring the previous layout at {}: {reason}",
                backup.display()
            );
            String::new()
        }
    }
}

/// What is on disk at a session path.
///
/// [`Missing`](Stored::Missing) is kept apart from
/// [`Unusable`](Stored::Unusable) because only the first is the ordinary first
/// run; the second is a file that exists and cannot be trusted, which is worth
/// a warning and worth falling back from.
enum Stored {
    Layout(String),
    Missing,
    Unusable(String),
}

/// Read `path` and decide whether what is there is a layout, without saying
/// anything about it: the callers differ on how loud each outcome is.
fn stored_at(path: &Path) -> Stored {
    match read_bounded(path) {
        Ok(contents) => match check_layout(&contents) {
            Ok(()) => Stored::Layout(contents),
            Err(reason) => Stored::Unusable(reason),
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Stored::Missing,
        Err(e) => Stored::Unusable(format!("could not read it: {e}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Two instances of the same user save into files of their own, so neither
    /// reads the other's arrangement back and neither save is a write over the
    /// other's.
    #[test]
    fn two_instances_keep_their_layouts_in_files_of_their_own() {
        let dir = scratch("two-instances");
        let desktop = dir.join(file_name(OsStr::new("wayland-1")));
        let nested = dir.join(file_name(OsStr::new("wayland-2")));
        assert_ne!(desktop, nested, "each instance has a file of its own");

        let desk_layout = r#"{"version":1,"workspaces":{"1":{"type":"leaf","app":"desktop"}}}"#;
        let nested_layout = r#"{"version":1,"workspaces":{"1":{"type":"leaf","app":"nested"}}}"#;
        save_at(&desktop, desk_layout).expect("the desktop's layout");
        save_at(&nested, nested_layout).expect("the nested instance's layout");

        assert_eq!(
            load_at(&desktop),
            desk_layout,
            "a nested instance's save leaves the desktop's layout alone"
        );
        assert_eq!(load_at(&nested), nested_layout);
        assert!(!temp_path(&desktop).exists() && !temp_path(&nested).exists());

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The reason the temp name carries a pid: staging a save starts by clearing
    /// whatever is at that name, so a name shared with another process is that
    /// process's staged file removed between its write and its rename. The save
    /// it belongs to then either fails at the rename — losing a layout the
    /// compositor believed it had stored — or renames the other instance's
    /// bytes into place.
    #[test]
    fn one_process_staging_a_save_does_not_unlink_another_s() {
        use std::io::Write as _;

        let dir = scratch("two-stages");
        let path = dir.join(file_name(OsStr::new("wayland-1")));
        let first = temp_path_for(&path, 4101);
        let second = temp_path_for(&path, 4102);
        assert_ne!(first, second, "a stage is named for its own process");

        let first_layout = r#"{"version":1,"workspaces":{"1":{"type":"leaf","app":"first"}}}"#;
        let second_layout = r#"{"version":1,"workspaces":{"1":{"type":"leaf","app":"second"}}}"#;
        let first_file = create_new(&first).expect("the first process's stage");
        write_durable(&first, first_file, |file| {
            file.write_all(first_layout.as_bytes())
        })
        .expect("the first process stages its save");
        let second_file = create_new(&second).expect("the second process's stage");
        write_durable(&second, second_file, |file| {
            file.write_all(second_layout.as_bytes())
        })
        .expect("the second process stages its save");
        assert_eq!(
            std::fs::read_to_string(&first).expect("the first process's stage"),
            first_layout,
            "the second process's staging must leave it alone"
        );

        // Both renames land, so neither save is lost.
        std::fs::rename(&first, &path).expect("the first process's rename");
        assert_eq!(load_at(&path), first_layout);
        std::fs::rename(&second, &path).expect("the second process's rename");
        assert_eq!(load_at(&path), second_layout);

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The file is named for the instance, and the display name it is keyed by
    /// cannot name a path outside the state directory or collapse to one that
    /// every instance shares.
    #[test]
    fn a_session_is_named_after_its_display() {
        let dir = PathBuf::from("/state/viewport");
        assert_eq!(
            dir.join(file_name(OsStr::new("wayland-1"))),
            dir.join("session-wayland-1.json")
        );

        for hostile in ["../../etc/passwd", "a/b", "..", "", "wäyland\n"] {
            let file = dir.join(file_name(OsStr::new(hostile)));
            assert_eq!(
                file.parent(),
                Some(dir.as_path()),
                "{hostile:?} must not name a file outside the state directory"
            );
            assert_ne!(
                file.file_name(),
                Some(OsStr::new("session.json")),
                "{hostile:?} must not fall back to the one name every instance shares"
            );
        }
        assert_eq!(
            dir.join(file_name(OsStr::new(""))),
            dir.join("session-unnamed.json"),
            "an instance with no name of its own does not share one"
        );
    }

    /// A directory of this test's own under the temporary directory, unique per
    /// call so the tests can run in parallel.
    fn scratch_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "viewport-session-{label}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).expect("a scratch directory");
        dir
    }

    /// A scratch directory for one recovery test: the state file is shared by
    /// definition, so a test that used the real one would be racing every
    /// other test in the binary.
    fn scratch(tag: &str) -> PathBuf {
        scratch_dir(&format!("recovery-{tag}"))
    }

    /// The saved text is what comes back, byte for byte. A session that was
    /// never written reads as empty rather than as a failure, because that is
    /// the ordinary first run; an *empty blob* is a different thing, and is
    /// refused rather than stored — see
    /// `session_recovery_refuses_an_empty_layout`.
    #[test]
    fn a_saved_layout_round_trips_and_a_missing_one_reads_as_empty() {
        let dir = scratch_dir("round-trip");
        let path = dir.join("session.json");

        assert_eq!(load_at(&path), "", "a missing session is an empty one");

        // A real payload comes back unchanged: the shell's own whitespace and
        // the multibyte titles it writes, with no added trailing newline.
        let layout = r#"{"version":1,"workspaces":{"3":{"type":"leaf","app":"firefox — ünïcode","weight":0.5}}}"#;
        save_at(&path, layout).expect("a layout");
        assert_eq!(load_at(&path), layout);

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The reason the layout is staged and renamed: a save that dies part way
    /// through — a full disk, a killed process — must leave the previous layout
    /// exactly as it was, and no half-written fragment behind.
    #[test]
    fn a_save_that_dies_mid_write_keeps_the_previous_session() {
        let dir = scratch_dir("mid-write");
        let path = dir.join("session.json");
        let previous = r#"{"version":1,"workspaces":{"3":{"type":"leaf","app":"old"}}}"#;
        save_at(&path, previous).expect("the previous session");

        let failed = publish(&path, |file| {
            use std::io::Write as _;
            // Some of the new layout lands, then the disk fills.
            file.write_all(b"{\"version\":1,\"workspaces\":{\"3\"")?;
            Err(std::io::Error::other("no space left on device"))
        });
        assert!(failed.is_err(), "the failed save must be reported");
        assert_eq!(
            load_at(&path),
            previous,
            "the last good layout must survive a save that failed mid-write"
        );
        assert!(
            !temp_path(&path).exists(),
            "the half-written stage must not be left in the state directory"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A temp file left by a save that was killed rather than failing is
    /// replaced on the next save, never appended into: the file being created
    /// fresh is what keeps a dead save's fragment out of the new layout.
    #[test]
    fn a_stale_temp_from_a_dead_save_is_replaced_not_appended_to() {
        let dir = scratch_dir("stale-temp");
        let path = dir.join("session.json");
        save_at(&path, r#"{"version":1,"workspaces":{}}"#).expect("a session");

        let temp = temp_path(&path);
        std::fs::write(
            &temp,
            b"{\"version\":1,\"workspaces\":{\"3\":{\"type\":\"lea",
        )
        .expect("a fragment from a save that died");

        let layout = r#"{"version":1,"workspaces":{}}"#;
        save_at(&path, layout).expect("a save over a dead save's stage");
        assert_eq!(load_at(&path), layout);
        assert!(
            !temp.exists(),
            "the replaced stage is gone after the rename"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The cap is enforced where the write happens, so an oversized layout
    /// cannot replace a good one even through a caller that skipped [`save`]'s
    /// own check.
    #[test]
    fn a_session_past_the_cap_is_refused_without_touching_the_stored_one() {
        let dir = scratch_dir("cap");
        let path = dir.join("session.json");
        save_at(&path, r#"{"version":1,"workspaces":{}}"#).expect("a session");

        let oversized = "x".repeat(MAX_SESSION_BYTES + 1);
        let err = save_at(&path, &oversized).expect_err("a layout past the cap");
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
        assert_eq!(load_at(&path), r#"{"version":1,"workspaces":{}}"#);
        assert!(!temp_path(&path).exists());

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The startup read is bounded and refuses a symlink at the final path.
    /// Both are security boundaries: the state directory is private, but another
    /// process of the same user can still replace its contents with a link or an
    /// enormous file before the compositor starts.
    #[test]
    fn a_session_is_small_regular_data_and_not_a_symlink() {
        let dir = std::env::temp_dir().join(format!(
            "viewport-session-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).expect("a scratch directory");
        let regular = dir.join("regular.json");
        std::fs::write(&regular, b"layout").expect("a small session");
        assert_eq!(
            read_bounded(&regular).expect("a small regular session"),
            "layout"
        );

        let link = dir.join("session.json");
        std::os::unix::fs::symlink(&regular, &link).expect("a session symlink");
        assert!(
            read_bounded(&link).is_err(),
            "a symlink must not be followed"
        );
        std::fs::remove_file(&link).expect("remove the symlink");

        let oversized = dir.join("oversized.json");
        let file = std::fs::File::create(&oversized).expect("a large session");
        file.set_len(MAX_SESSION_BYTES as u64 + 1)
            .expect("its reported size");
        drop(file);
        assert_eq!(
            read_bounded(&oversized).unwrap_err().kind(),
            std::io::ErrorKind::InvalidData,
            "a file past the cap must be refused before its contents are read"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A layout the shell could actually restore, used by the recovery tests
    /// below.
    const LAYOUT: &str = r#"{"version":1,"workspaces":{"1":{"type":"split","children":[]}}}"#;

    /// A document cut off in the middle of the write is not a layout, and
    /// saving one must not overwrite the layout that is still on disk.
    ///
    /// This is the failure the temp-and-rename exists for, caught one step
    /// earlier: the *blob itself* can arrive truncated — a client that died
    /// mid-send, a page torn down between serialising and sending — and
    /// writing it over a good file leaves a desktop that comes back empty
    /// with the previous arrangement already gone.
    #[test]
    fn session_recovery_refuses_a_truncated_layout() {
        let dir = scratch("truncated");
        let file = dir.join("session.json");
        save_at(&file, LAYOUT).expect("a complete layout saves");

        let truncated = &LAYOUT[..LAYOUT.len() / 2];
        let err = save_at(&file, truncated).expect_err("half a layout is not one");
        assert_eq!(
            err.kind(),
            std::io::ErrorKind::InvalidInput,
            "a truncated document is refused as input, not written"
        );

        assert_eq!(
            std::fs::read_to_string(&file).expect("the previous layout"),
            LAYOUT,
            "the last good layout survives a refused save"
        );
        assert_eq!(load_at(&file), LAYOUT);
        assert!(
            !temp_path(&file).exists(),
            "a refused save leaves no temp behind"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// An empty blob is the same failure with nothing in it: a client with
    /// nothing to say, or a page that was torn down before it said anything.
    #[test]
    fn session_recovery_refuses_an_empty_layout() {
        let dir = scratch("empty");
        let file = dir.join("session.json");

        // Nothing has been saved yet: a refused save does not create the file.
        assert!(save_at(&file, "").is_err());
        assert!(!file.exists(), "an empty state must not create the file");

        save_at(&file, LAYOUT).expect("a complete layout saves");
        // Whitespace is empty too, and so is a blob that is only a newline —
        // exactly what a save raced by a shutdown can produce.
        for empty in ["", "   ", "\n"] {
            assert!(save_at(&file, empty).is_err(), "{empty:?} is not a layout");
        }
        assert_eq!(
            std::fs::read_to_string(&file).expect("the previous layout"),
            LAYOUT
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Valid JSON that is not an object is still not this format. The restore
    /// path reads its version header off the top level, so a `null` or
    /// an array is a document from something else — and saving one would put
    /// the session file in a state no shell can restore from.
    #[test]
    fn session_recovery_refuses_json_that_is_not_an_object() {
        let dir = scratch("non-object");
        let file = dir.join("session.json");
        save_at(&file, LAYOUT).expect("a complete layout saves");

        for blob in ["null", "[]", "[1,2]", "\"layout\"", "1"] {
            let err = save_at(&file, blob).expect_err(blob);
            assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput, "{blob}");
        }
        assert_eq!(
            std::fs::read_to_string(&file).expect("the previous layout"),
            LAYOUT
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A JSON object is not yet a layout. The restore path checks the version
    /// header before reading anything else and returns unless the top-level
    /// `version` is the integer `1` (`data/shell/session.js`), so saving a
    /// document without that header over a good layout loses the arrangement
    /// exactly as saving an empty blob does — `{}` and `{"probe":42}` are the
    /// shapes a client that never built a layout sends. `workspaces` is the
    /// shell's: the checker neither requires nor reads it.
    #[test]
    fn session_recovery_refuses_a_document_without_a_version_header() {
        let dir = scratch("no-version-header");
        let file = dir.join("session.json");
        save_at(&file, LAYOUT).expect("a complete layout saves");

        for blob in [
            "{}",
            r#"{"probe":42}"#,
            r#"{"workspaces":{}}"#,
            r#"{"layout":"tiling","workspaces":{}}"#,
            r#"{"version":2,"workspaces":{}}"#,
            r#"{"version":"1","workspaces":{}}"#,
            r#"{"version":1.0,"workspaces":{}}"#,
        ] {
            let err = save_at(&file, blob).expect_err(blob);
            assert_eq!(
                err.kind(),
                std::io::ErrorKind::InvalidInput,
                "{blob} has no version header this shell restores"
            );
        }
        assert_eq!(
            std::fs::read_to_string(&file).expect("the previous layout"),
            LAYOUT,
            "the last good layout survives a refused save"
        );
        assert!(
            !temp_path(&file).exists(),
            "a refused save leaves no temp behind"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The version header is the whole of the check: any complete object
    /// carrying it saves, whatever else it holds, and comes back byte for
    /// byte. In particular `workspaces` is not required — the layout model
    /// below the header is the shell's, and the shell refuses a tree it cannot
    /// restore when it reads the file back.
    #[test]
    fn a_version_header_is_all_the_check_requires() {
        let dir = scratch("version-header-only");
        let file = dir.join("session.json");
        save_at(&file, LAYOUT).expect("a complete layout saves");

        for blob in [
            r#"{"version":1}"#,
            r#"{"version":1,"probe":42}"#,
            r#"{"version":1,"workspaces":[]}"#,
            r#"{"version":1,"workspaces":"all"}"#,
            r#"{"version":1,"workspaces":{},"workspaces":{}}"#,
        ] {
            save_at(&file, blob).expect(blob);
            assert_eq!(
                std::fs::read_to_string(&file).expect("the saved layout"),
                blob,
                "{blob} is stored verbatim"
            );
            assert_eq!(load_at(&file), blob, "{blob} comes back verbatim");
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Keys this version has never heard of are the next version's, and a save
    /// puts the bytes back exactly as they arrived: no re-serialisation, no
    /// key ordering, no dropped fields.
    #[test]
    fn session_recovery_keeps_unknown_keys_on_rewrite() {
        let dir = scratch("unknown-keys");
        let file = dir.join("session.json");
        // Deliberately not the shape this version would write: an extra
        // top-level key, a nested object it knows nothing about, and spacing
        // serde would not choose.
        let blob = "{\n  \"version\": 1,\n  \"from_the_future\": {\"a\": [1, 2]},\n  \"workspaces\": {}\n}";

        save_at(&file, blob).expect("a forward-compatible layout saves");
        assert_eq!(
            std::fs::read_to_string(&file).expect("the saved layout"),
            blob,
            "the document is stored verbatim, unknown keys and all"
        );
        assert_eq!(load_at(&file), blob);

        // And a second save of what was loaded changes nothing.
        let loaded = load_at(&file);
        save_at(&file, &loaded).expect("a load-save round trip");
        assert_eq!(
            std::fs::read_to_string(&file).expect("the layout after a rewrite"),
            blob,
            "a rewrite must not drop or reorder the keys it does not understand"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Something that is not a regular file where the session should be is
    /// refused, not replaced. A directory is the case a crash or a mistaken
    /// `mkdir` produces; a symbolic link is the case a dotfile manager owns.
    #[test]
    fn session_recovery_refuses_a_directory_where_the_file_goes() {
        let dir = scratch("directory");
        let file = dir.join("session.json");
        std::fs::create_dir(&file).expect("a directory in the file's place");
        std::fs::write(file.join("keep"), b"not a layout").expect("its contents");

        let err = save_at(&file, LAYOUT).expect_err("a directory is not overwritten");
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);

        assert!(file.is_dir(), "the directory must still be there");
        assert_eq!(
            std::fs::read(file.join("keep")).expect("its contents"),
            b"not a layout",
            "nothing inside it is touched"
        );
        assert!(
            !temp_path(&file).exists(),
            "a refused save leaves no temp behind"
        );

        // And a read of it is "no saved layout", not a startup failure: a
        // compositor that cannot read its state still has to come up.
        assert_eq!(load_at(&file), "");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn session_recovery_does_not_replace_a_symlinked_state() {
        let dir = scratch("symlink");
        let target = dir.join("managed.json");
        std::fs::write(&target, LAYOUT).expect("the managed file");
        let file = dir.join("session.json");
        std::os::unix::fs::symlink(&target, &file).expect("a managed symlink");

        let err = save_at(&file, LAYOUT).expect_err("a symlink is not replaced");
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
        assert!(
            file.symlink_metadata()
                .expect("the link")
                .file_type()
                .is_symlink(),
            "the link itself is untouched"
        );
        assert_eq!(
            std::fs::read_to_string(&target).expect("the target"),
            LAYOUT,
            "and so is what it points at"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A save killed between writing its temp and renaming it leaves the old
    /// layout in charge, and the next save starts again rather than appending
    /// to the half-written one.
    #[test]
    fn session_recovery_survives_an_interrupted_rename() {
        let dir = scratch("interrupted");
        let file = dir.join("session.json");
        save_at(&file, LAYOUT).expect("a complete layout saves");

        // What a crash between `write_durable` and `rename` leaves behind: a
        // temp that is complete, and a temp that is not. Neither may be
        // mistaken for the session.
        let temp = temp_path(&file);
        std::fs::write(&temp, &LAYOUT[..LAYOUT.len() / 2]).expect("a half-written temp");
        assert_eq!(
            load_at(&file),
            LAYOUT,
            "the real file wins over a half-written temp"
        );

        let next = r#"{"version":1,"workspaces":{}}"#;
        save_at(&file, next).expect("the save after an interrupted one");
        assert_eq!(
            std::fs::read_to_string(&file).expect("the saved layout"),
            next
        );
        assert!(!temp.exists(), "the stale temp is replaced, not left");

        // A temp that is itself a complete layout is still not the session:
        // it was never renamed, so it was never announced.
        std::fs::write(&temp, LAYOUT).expect("a complete temp from a crashed save");
        assert_eq!(load_at(&file), next, "an un-renamed temp is not loaded");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A save that fails to stage its temp leaves the destination alone: the
    /// failure is reported, and what was there before is what is there after.
    #[test]
    fn session_recovery_keeps_the_old_layout_when_the_write_fails() {
        use std::os::unix::fs::PermissionsExt as _;

        // Root ignores the directory's mode, so there is no way to make the
        // staging write fail for it.
        if unsafe { libc::geteuid() } == 0 {
            return;
        }

        let dir = scratch("write-fails");
        let file = dir.join("session.json");
        save_at(&file, LAYOUT).expect("a complete layout saves");

        // A state directory that takes no new entries, which is the shape a
        // read-only or full one takes from here: neither the fixed temp name
        // nor any fallback can be opened.
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o500))
            .expect("a state directory nothing can be written into");

        let staged = save_at(&file, r#"{"version":1,"workspaces":{}}"#);
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))
            .expect("the directory mode back");

        assert!(staged.is_err(), "a save that cannot stage its temp fails");
        assert_eq!(
            std::fs::read_to_string(&file).expect("the previous layout"),
            LAYOUT,
            "a failed save never touches the destination"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A directory parked on the fixed temp name is not a reason to stop
    /// saving: `remove_file` cannot clear it, and a compositor saving a layout
    /// has no business deleting a tree it did not create.
    ///
    /// Found in the state directory by a save that was killed in the wrong
    /// instant, by a package that unpacked something into it, or by a
    /// `mkdir` at the wrong moment — after which every save used to fail for
    /// the rest of the session, a line a second, and the layout was never
    /// written again.
    #[test]
    fn session_recovery_saves_past_a_name_that_cannot_be_cleared() {
        let dir = scratch("squatter");
        let path = dir.join("session.json");
        save_at(&path, LAYOUT).expect("the previous session");

        let squatter = temp_path(&path);
        std::fs::create_dir(&squatter).expect("a directory on the temp name");
        std::fs::write(squatter.join("keep"), b"not ours").expect("its contents");

        let next = r#"{"version":1,"workspaces":{}}"#;
        save_at(&path, next).expect("a save past a temp name that cannot be cleared");
        assert_eq!(load_at(&path), next, "the layout is written anyway");

        // The entry in the way is left exactly as it was.
        assert_eq!(
            std::fs::read(squatter.join("keep")).expect("its contents"),
            b"not ours",
            "nothing inside the entry in the way is touched"
        );

        // And the staging name used instead is renamed away like any other. The
        // replaced layout is the one entry the save is meant to leave: it is
        // kept as the `.bak` beside the primary.
        let session_name = path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        let squatter_name = squatter
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        let backup_name = backup_path(&path)
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        let leftovers: Vec<String> = std::fs::read_dir(&dir)
            .expect("the state directory")
            .map(|entry| {
                entry
                    .expect("an entry")
                    .file_name()
                    .to_string_lossy()
                    .into_owned()
            })
            .filter(|name| *name != session_name && *name != squatter_name && *name != backup_name)
            .collect();
        assert!(
            leftovers.is_empty(),
            "a save must not leave its stage behind: {leftovers:?}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The layout a save replaces is kept beside it, one generation deep.
    ///
    /// This is the recourse for the one failure [`check_layout`] cannot see: a
    /// blob that is a complete document and describes nothing. The file itself
    /// is still replaced — an emptied desktop is a real desktop — but the
    /// arrangement it replaced is no longer gone the moment the rename lands.
    #[test]
    fn a_save_keeps_the_layout_it_replaced_as_a_backup() {
        let dir = scratch("backup-kept");
        let file = dir.join("session.json");
        let backup = backup_path(&file);

        save_at(&file, LAYOUT).expect("a first layout");
        assert!(
            !backup.exists(),
            "a first save has no previous layout to keep"
        );

        let empty = r#"{"version":1,"workspaces":{}}"#;
        save_at(&file, empty).expect("a save with nothing in it");
        assert_eq!(
            std::fs::read_to_string(&file).expect("the primary"),
            empty,
            "the new layout is the one that loads"
        );
        assert_eq!(
            std::fs::read_to_string(&backup).expect("the replaced layout"),
            LAYOUT,
            "the layout the save replaced is kept beside it"
        );

        // One generation, not a history: the third save takes the second one's
        // place as the backup and the first is gone.
        save_at(&file, LAYOUT).expect("a third layout");
        assert_eq!(
            std::fs::read_to_string(&backup).expect("the replaced layout"),
            empty
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// One fault that repeats is one line a minute, not a line a second: the
    /// shell asks for a save on every layout change, so a state directory that
    /// refuses the write would otherwise own the log.
    #[test]
    fn a_save_that_keeps_failing_is_reported_once_a_minute() {
        let start = std::time::Instant::now();
        let minute = SAVE_FAILURE_LOG_REPEAT;
        let mut gate = None;

        assert_eq!(
            fold_save_failure(&mut gate, start),
            Some(0),
            "the first failure is reported at once"
        );

        for second in 1..minute.as_secs() {
            assert_eq!(
                fold_save_failure(&mut gate, start + std::time::Duration::from_secs(second)),
                None,
                "a repeat inside the window is not a line of its own"
            );
        }

        assert_eq!(
            fold_save_failure(&mut gate, start + minute),
            Some(minute.as_secs() as u32 - 1),
            "the next line says how many were folded into it"
        );

        // What `save` does after a save that worked: the gate is cleared, so
        // the next failure is not made to wait out a window that ended on a
        // different fault.
        gate = None;
        assert_eq!(
            fold_save_failure(&mut gate, start + minute),
            Some(0),
            "a failure after a successful save is reported at once"
        );
    }

    /// A primary that is no longer a layout — truncated by a crash, half edited
    /// by hand, not a regular file at all — is not the end of the saved
    /// arrangement: the generation it replaced is still there and is what comes
    /// back.
    #[test]
    fn an_unusable_primary_falls_back_to_the_previous_layout() {
        let dir = scratch("fallback");
        let file = dir.join("session.json");
        save_at(&file, LAYOUT).expect("a real layout");
        save_at(&file, r#"{"version":1,"workspaces":{}}"#).expect("a second one");

        // The shapes a crash, a hand edit or another process can leave at the
        // primary path. None of them is a layout.
        for broken in [&LAYOUT[..LAYOUT.len() / 2], "", "null", "[]", "1"] {
            std::fs::write(&file, broken).expect("a broken primary");
            assert_eq!(
                load_at(&file),
                LAYOUT,
                "{broken:?} is not a layout, so the previous one restores"
            );
        }

        // And a primary that is not a file: the read refuses it for the same
        // reason a save does, and the fallback still holds.
        std::fs::remove_file(&file).expect("clear the way for a directory");
        std::fs::create_dir(&file).expect("a directory in the file's place");
        assert_eq!(load_at(&file), LAYOUT, "a directory is not a layout either");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A crash between the two renames in [`publish`] leaves no primary at all.
    /// The backup is then the only layout on disk, and it is the one that
    /// comes back rather than an empty desktop.
    #[test]
    fn a_missing_primary_restores_the_previous_layout() {
        let dir = scratch("missing-primary");
        let file = dir.join("session.json");
        save_at(&file, LAYOUT).expect("a real layout");
        save_at(&file, r#"{"version":1,"workspaces":{}}"#).expect("a second one");

        std::fs::remove_file(&file).expect("the crash between the renames");
        assert_eq!(
            load_at(&file),
            LAYOUT,
            "the backup is the only layout left, so it must be the one restored"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Two broken generations is still an empty session rather than a startup
    /// failure — the rule the primary alone followed before there was a backup.
    #[test]
    fn two_broken_generations_read_as_no_saved_layout() {
        let dir = scratch("both-broken");
        let file = dir.join("session.json");
        save_at(&file, LAYOUT).expect("a real layout");
        save_at(&file, r#"{"version":1,"workspaces":{}}"#).expect("a second one");

        std::fs::write(&file, "{\"version\":1,").expect("a half-written primary");
        std::fs::write(backup_path(&file), "{\"version\":1,").expect("a half-written backup");
        assert_eq!(load_at(&file), "", "nothing usable is no saved layout");

        // A symlink where the backup should be is not followed, for the same
        // reason the primary is not: the read is bounded and the target is not
        // the compositor's to trust.
        std::fs::remove_file(backup_path(&file)).expect("remove the broken backup");
        let target = dir.join("managed.json");
        std::fs::write(&target, LAYOUT).expect("the managed file");
        std::os::unix::fs::symlink(&target, backup_path(&file)).expect("a managed symlink");
        assert_eq!(load_at(&file), "", "a symlinked backup is not followed");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// An arrangement that has not moved since the last save is not written
    /// again.
    ///
    /// The shell re-sends the whole document on every debounce, so the same
    /// bytes arriving twice is the ordinary case after a drag that ended where
    /// it started — and writing them again is a parse and two `sync_all`s for
    /// a file that is already right.
    #[test]
    fn an_unchanged_layout_is_not_saved_twice() {
        let writer = Writer::default();
        let file = PathBuf::from("session-wayland-1.json");
        writer.submit(file.clone(), LAYOUT.to_owned());
        assert_eq!(writer.accepted(), 1, "the first layout is taken");

        // What a writer that succeeded does with it.
        let (generation, path, state) = writer.take();
        writer.finished(generation, &path, &state, true);

        writer.submit(file.clone(), LAYOUT.to_owned());
        assert_eq!(
            writer.accepted(),
            1,
            "the same bytes are not handed over a second time"
        );

        writer.submit(file, r#"{"version":1,"workspaces":{"1":{}}}"#.to_owned());
        assert_eq!(writer.accepted(), 2, "a layout that changed is");
    }

    /// A save that did not reach the disk is not what is on disk: the next
    /// identical blob is a retry, not a repeat.
    #[test]
    fn a_layout_that_failed_to_write_is_saved_again() {
        let writer = Writer::default();
        writer.submit(PathBuf::from("session.json"), LAYOUT.to_owned());
        let (generation, path, state) = writer.take();
        // The state directory is full, or gone, or read-only.
        writer.finished(generation, &path, &state, false);

        writer.submit(PathBuf::from("session.json"), LAYOUT.to_owned());
        assert_eq!(
            writer.accepted(),
            2,
            "a blob that never landed must not be skipped as unchanged"
        );
    }

    /// Leaving waits for the save in flight.
    ///
    /// The write is on the writer thread, so the process can otherwise finish
    /// while the layout is still in the page cache of a thread that is about
    /// to be killed by `_exit`.
    #[test]
    fn flushing_waits_for_the_layout_in_flight() {
        let writer = Arc::new(Writer::default());
        writer.submit(PathBuf::from("session.json"), LAYOUT.to_owned());

        // A writer that holds the blob until this test lets it go, so the
        // flush below has something to wait for.
        let held = Arc::new((Mutex::new(false), Condvar::new()));
        let writing = Arc::clone(&writer);
        let release = Arc::clone(&held);
        let thread = std::thread::spawn(move || {
            let (generation, path, state) = writing.take();
            let (lock, condvar) = &*release;
            let mut released = lock.lock().expect("the gate");
            while !*released {
                released = condvar.wait(released).expect("the gate");
            }
            drop(released);
            writing.finished(generation, &path, &state, true);
        });

        let (done, waited) = std::sync::mpsc::channel();
        let flushing = Arc::clone(&writer);
        let flusher = std::thread::spawn(move || {
            flushing.drain();
            let _ = done.send(());
        });
        assert!(
            waited
                .recv_timeout(std::time::Duration::from_millis(150))
                .is_err(),
            "the flush must wait for the save that is still being written"
        );

        // Let it land; the flush returns once it has.
        {
            let (lock, condvar) = &*held;
            *lock.lock().expect("the gate") = true;
            condvar.notify_all();
        }
        assert!(
            waited
                .recv_timeout(std::time::Duration::from_secs(10))
                .is_ok(),
            "the flush returns once the save has landed"
        );
        thread.join().expect("the writer");
        flusher.join().expect("the flush");
    }

    /// One contract for the version header and non-integer versions (item 4):
    /// the checker validates every `version` occurrence and refuses a
    /// non-integer token, exactly as the shell's `layoutContractRefusal`
    /// refuses the same bytes on restore. `workspaces` is not the checker's:
    /// it is stored like any other key below the header.
    #[test]
    fn a_duplicate_version_or_float_version_is_not_a_layout() {
        for blob in [
            r#"{"version":2,"version":1,"workspaces":{}}"#,
            r#"{"version":1,"version":1,"workspaces":{}}"#,
            r#"{"version":1.0,"workspaces":{}}"#,
            r#"{"version":1e0,"workspaces":{}}"#,
        ] {
            assert!(check_layout(blob).is_err(), "{blob} is not a layout");
        }
        assert!(
            check_layout(r#"{"version":1,"workspaces":{}}"#).is_ok(),
            "the plain document is a layout"
        );
        // The shell refuses a duplicate `workspaces` key when it restores;
        // below the header it is otherwise just another key to this checker.
        assert!(
            check_layout(r#"{"version":1,"workspaces":{},"workspaces":{}}"#).is_ok(),
            "a duplicate workspaces key is not the header's business"
        );
    }

    /// The dedup is by digest, and an identical blob is answered by the
    /// earlier save's outcome (item 3): `submit` returns generation 0 for it,
    /// and `Pending` holds one copy of the blob, not three.
    #[test]
    fn an_identical_blob_is_deduped_by_digest_not_retained() {
        let writer = Writer::default();
        let file = PathBuf::from("session.json");
        let first = writer.submit(file.clone(), LAYOUT.to_owned());
        assert!(first > 0, "the first blob is accepted as a generation");
        let again = writer.submit(file.clone(), LAYOUT.to_owned());
        assert_eq!(again, 0, "the identical blob is deduped, generation 0");
        assert_eq!(writer.accepted(), 1, "nothing new was submitted");
        // A different blob is a new generation, and only the newest blob is
        // kept whole: `last` is a digest now, not a second copy.
        let changed = writer.submit(file, r#"{"version":1,"workspaces":{"1":{}}}"#.to_owned());
        assert!(changed > first, "a changed blob is a new generation");
        let pending = writer.lock();
        assert_eq!(pending.newest.len(), 1, "one blob kept per file");
        assert_eq!(pending.last.len(), 1, "one digest kept per file");
    }

    /// A failed asynchronous write is reported to its sender (item 6):
    /// `finished(false)` records the generation in the failures list, and
    /// `drain_outcome` reads it as Failed until a newer save lands.
    #[test]
    fn a_failed_write_is_recorded_for_its_sender() {
        let writer = Writer::default();
        let file = PathBuf::from("session.json");
        let generation = writer.submit(file.clone(), LAYOUT.to_owned());
        let (taken, path, state) = writer.take();
        assert_eq!(taken, generation);
        writer.finished(generation, &path, &state, false);

        let failures = writer.take_failures();
        assert_eq!(failures, vec![(generation, file.clone())]);
        assert!(writer.take_failures().is_empty(), "the list is drained");

        let (landed, failed) = writer.outcomes();
        assert_eq!(
            drain_outcome(&landed, &failed, &file, generation),
            FlushOutcome::Failed,
            "the failed save reads as failed"
        );
        // A newer save that lands supersedes the failure for the file.
        let next = writer.submit(file.clone(), LAYOUT.to_owned());
        assert!(next > generation, "the retry is a new generation");
        writer.finished(next, &file, LAYOUT, true);
        let (landed, failed) = writer.outcomes();
        assert_eq!(
            drain_outcome(&landed, &failed, &file, next),
            FlushOutcome::Landed,
            "the landed retry reads as landed"
        );
    }

    /// Orphaned staging files from killed writers are swept (item 7):
    /// another pid's `<file>.<pid>.tmp` and the unique-fallback shape go;
    /// our own stage, the session file, its backup, and a directory on a
    /// stage name stay.
    #[test]
    fn orphaned_stage_files_are_swept() {
        let dir = scratch_dir("orphan-sweep");
        let ours = std::process::id();
        let other = ours + 41;
        let keep_session = dir.join("session-wayland-1.json");
        let keep_backup = dir.join("session-wayland-1.json.bak");
        let keep_ours = dir.join(format!("session-wayland-1.json.{ours}.tmp"));
        let gone_pid = dir.join(format!("session-wayland-1.json.{other}.tmp"));
        let gone_unique = dir.join(format!("session-wayland-1.json.tmp.{other}.7"));
        let keep_dir = dir.join(format!("session-wayland-1.json.{}.tmp", other + 1));
        for path in [
            &keep_session,
            &keep_backup,
            &keep_ours,
            &gone_pid,
            &gone_unique,
        ] {
            std::fs::write(path, b"layout").expect("a planted file");
        }
        std::fs::create_dir(&keep_dir).expect("a directory on a stage name");

        sweep_session_temps(&dir);

        assert!(keep_session.exists(), "the session file stays");
        assert!(keep_backup.exists(), "the backup stays");
        assert!(keep_ours.exists(), "our own stage stays");
        assert!(!gone_pid.exists(), "another pid's stage is swept");
        assert!(!gone_unique.exists(), "the unique fallback stage is swept");
        assert!(keep_dir.exists(), "a directory is never removed");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The object check reads the document without keeping it, and still says
    /// no to everything that is not exactly one complete object.
    #[test]
    fn a_layout_check_reads_the_document_and_keeps_nothing() {
        let nested = r#"{"version":1,"workspaces":{"1":{"type":"split","children":[{"type":"leaf","app":{"nested":[1,2,{"x":null}]}}]}}}"#;
        assert!(
            check_layout(nested).is_ok(),
            "one nested object is a layout"
        );

        // Exactly one: not "contains an object", and not "starts with one".
        assert!(
            check_layout(&format!("[{nested}]")).is_err(),
            "an array of layouts is not a layout"
        );
        assert!(
            check_layout(&format!("{nested} {{}}")).is_err(),
            "a document with something after the object is not one object"
        );

        // Nesting is not bounded here, and that is the one thing that changed:
        // the limit was serde_json's, protecting the `Value` this used to
        // build (a `Value` drops recursively), and no tree is built now —
        // `IgnoredAny` skips a value with its own stack, so a document deep
        // enough to overflow a reader is read or refused, never fatal.
        //
        // It stays the shell's to bound, where the limit belongs: `reviveNode`
        // walks iteratively under the node budget (the depth bound is derived
        // from it) and the parse itself is in a `try`/`catch`, which is what an
        // over-deep document reaches.
        //
        // The depth is below the header, where everything is the shell's:
        // this checker only has to get past the tokens, and the shell bounds
        // the walk where it rebuilds the tree, under `MAX_SESSION_NODES`.
        let mut deep = String::from(r#"{"version":1,"workspaces":"#);
        deep.push_str(&"{\"a\":".repeat(50_000));
        deep.push('1');
        deep.push_str(&"}".repeat(50_000));
        deep.push('}');
        assert!(
            check_layout(&deep).is_ok(),
            "one complete object, however deeply nested"
        );
    }

    /// A save reports its settlement however it ends, so the sender the event
    /// loop recorded for it can be dropped.
    ///
    /// The writer used to record only *failures*, and the per-generation sender
    /// map in `apply.rs` removed an entry only when the failure was answered —
    /// so every save that landed (the ordinary case) left one behind for the
    /// life of the process. The threaded writer cannot be driven
    /// deterministically from a test, because the thread takes the blob
    /// whenever it gets to it, so the bookkeeping is exercised on a `Writer`
    /// of its own: `submit` and `finished` are the same code the thread runs.
    #[test]
    fn a_save_reports_its_settlement_however_it_ends() {
        let writer = Writer {
            pending: Mutex::new(Pending::default()),
            landed: Condvar::new(),
            threaded: false,
        };
        let path = PathBuf::from("/nonexistent/viewport/session-settled.json");

        let first = writer.submit(path.clone(), "{\"version\":1}".to_owned());
        assert!(first > 0, "a new blob is a new generation");
        assert!(
            writer.take_settled().is_empty(),
            "nothing has settled: the writer has not taken it yet"
        );

        // The same bytes again: deduped, so no generation of its own and
        // nothing of its own to settle.
        assert_eq!(
            writer.submit(path.clone(), "{\"version\":1}".to_owned()),
            0,
            "an identical blob is deduped"
        );
        assert!(writer.take_settled().is_empty());

        // The writer takes it and the write lands — settled, and not a failure
        // to answer.
        let (taken, taken_path, taken_blob) = writer.take();
        assert_eq!((taken, taken_path.clone()), (first, path.clone()));
        writer.finished(taken, &taken_path, &taken_blob, true);
        assert_eq!(
            writer.take_settled(),
            vec![first],
            "a write that landed is settled too, not only a failed one"
        );
        assert!(
            writer.take_failures().is_empty(),
            "a write that landed is not a failure to answer"
        );

        // A newer blob for the same file replaces one the writer never took.
        // The older save will never be written and never fail, so its fate is
        // the newer one's and it is settled the moment it is replaced.
        let second = writer.submit(path.clone(), "{\"version\":1,\"a\":2}".to_owned());
        let third = writer.submit(path.clone(), "{\"version\":1,\"a\":3}".to_owned());
        assert_eq!(
            writer.take_settled(),
            vec![second],
            "the superseded generation settles when a newer save replaces it"
        );

        // And the one it does take settles however its write ends — here
        // failed, so it is settled *and* in the failure list the event loop
        // answers from.
        let (taken, taken_path, taken_blob) = writer.take();
        assert_eq!((taken, taken_path.clone()), (third, path.clone()));
        writer.finished(taken, &taken_path, &taken_blob, false);
        assert_eq!(writer.take_settled(), vec![third]);
        assert_eq!(
            writer.take_failures(),
            vec![(third, path)],
            "a failed write still reaches the client that asked for it"
        );
    }
}
