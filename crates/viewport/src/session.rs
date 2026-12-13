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
// Unread, but not unchecked. The layout model belongs to the shell, so
// nothing here parses it into its parts, but the shape the restore path reads
// off the top level — a `version` of 1 and a `workspaces` object — is the one
// thing every version of that format has in common and the one thing a
// half-finished write or a page that never built a layout cannot fake.
// [`check_layout`] is the boundary: a blob that is not one is never written
// over a good layout and is never handed back as one.
//
// A complete document can still be the wrong one: a page that lost track of
// its windows saves a layout with nothing in it, and that parses. So the
// layout a save replaces is also moved aside as the `.bak` beside it, one
// generation deep, and [`load_at`] falls back to it when the primary is not
// there or is not a layout — the last good arrangement is then recoverable
// even though nothing here could tell that the replacement was empty.

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};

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
///     path reads `version` and `workspaces` off the top level, so anything
///     else is a document from something that is not this format.
///   * an object without the top-level keys the restore path reads — `{}`, a
///     `version` other than [`LAYOUT_VERSION`], or a `workspaces` that is not
///     an object. `data/shell/session.js` returns unless `version` is `1` and
///     takes its trees from `saved.workspaces`, so `session.save --state
///     '{}'` — a page that serialised the wrong thing, or a script — wrote
///     over a good layout with a document the shell restores as nothing: the
///     file kept its bytes and the desktop came back empty, which is the loss
///     the two refusals above already exist to prevent. `{}` in particular is
///     the shape a client that never built a layout sends.
///
/// What it does *not* do is look inside. Keys this version has never heard of
/// are the next version's, and they survive a rewrite untouched because the
/// bytes are written back exactly as they arrived.
fn check_layout(state: &str) -> Result<(), String> {
    if state.trim().is_empty() {
        return Err("the state is empty".to_owned());
    }
    let layout = match serde_json::from_str::<serde_json::Value>(state) {
        Ok(layout) => layout,
        Err(e) => return Err(format!("the state is not complete JSON: {e}")),
    };
    let serde_json::Value::Object(layout) = layout else {
        return Err("the state is not a JSON object".to_owned());
    };
    match layout.get("version") {
        Some(serde_json::Value::Number(version)) if version.as_u64() == Some(LAYOUT_VERSION) => {}
        Some(_) => {
            return Err(format!(
                "the state's version is not {LAYOUT_VERSION}, the only one the shell restores"
            ))
        }
        None => return Err("the state has no version".to_owned()),
    }
    match layout.get("workspaces") {
        Some(serde_json::Value::Object(_)) => Ok(()),
        Some(_) => Err("the state's workspaces is not a JSON object".to_owned()),
        None => Err("the state has no workspaces".to_owned()),
    }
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
/// in exchange for a save that cannot be stolen between its write and its
/// rename.
///
/// The pid is not quite a name nothing else can be sitting on, though: an entry
/// `remove_file` cannot clear — a directory parked there, say — keeps the
/// staging step from opening it. That is not a reason to stop saving for the
/// rest of the session, so [`create_stage`] falls back to
/// [`unique_temp_path`].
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

/// Save the layout for `display`, or say why it was not written.
///
/// The reason goes back to the caller as well as to the log: `session.save`
/// answers a refusal with an `error` event, and silence is the one answer it
/// cannot give — the CLI sends a no-reply message behind a barrier and reads
/// the barrier's arrival as success, so a silent refusal is reported as a save
/// that landed while the file still holds the previous layout.
///
/// The log line itself is folded: a state directory that refuses the write
/// turns every layout change into a failure, so only the first one in each
/// [`SAVE_FAILURE_LOG_REPEAT`] window is written down, with the ones held back
/// counted into the next line that goes out. The `Result` is unaffected — the
/// caller is told about every refusal.
pub fn save(display: &OsStr, state: &str) -> Result<(), String> {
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
    match save_at(&path, state) {
        // A save that worked clears the gate: nothing is being folded any
        // more, so the next failure is worth a line of its own rather than
        // being charged to a window that ended on the previous fault.
        Ok(()) => {
            *SAVE_FAILURE_LOG.lock().unwrap_or_else(|e| e.into_inner()) = None;
            Ok(())
        }
        Err(e) => {
            // Folded or not, the refusal still goes back to the caller: an
            // unanswered `save` reads as one that landed.
            report_save_failure(&path, &e);
            Err(e.to_string())
        }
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
    /// path reads `version` and `workspaces` off the top level, so a `null` or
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

    /// A JSON object is not yet a layout. The restore path reads `version` and
    /// `workspaces` off the top level and restores only a document whose
    /// `version` is `1` with an object under `workspaces`
    /// (`data/shell/session.js`), so saving anything else over a good layout
    /// loses the arrangement exactly as saving an empty blob does — `{}` is the
    /// shape a client that never built a layout sends.
    #[test]
    fn session_recovery_refuses_a_document_without_the_keys_the_restore_reads() {
        let dir = scratch("no-restore-keys");
        let file = dir.join("session.json");
        save_at(&file, LAYOUT).expect("a complete layout saves");

        for blob in [
            "{}",
            r#"{"version":1}"#,
            r#"{"workspaces":{}}"#,
            r#"{"version":1,"workspaces":[]}"#,
            r#"{"version":1,"workspaces":"all"}"#,
            r#"{"version":2,"workspaces":{}}"#,
            r#"{"version":"1","workspaces":{}}"#,
            r#"{"layout":"tiling","workspaces":{}}"#,
        ] {
            let err = save_at(&file, blob).expect_err(blob);
            assert_eq!(
                err.kind(),
                std::io::ErrorKind::InvalidInput,
                "{blob} is not a layout the restore path could read"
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
}
