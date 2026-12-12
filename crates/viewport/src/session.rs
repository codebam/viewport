// SPDX-License-Identifier: GPL-3.0-or-later
//
// The saved layout. Ports src/session.c.
//
// Restarting the compositor kills every client with it, so nothing here
// preserves processes — it preserves *places*. The shell writes down its own
// tree with each window replaced by the application that was in it, and this
// hands the text back unread.

use std::path::{Path, PathBuf};

#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _};

/// `$XDG_STATE_HOME/viewport/session.json`, falling back to
/// `~/.local/state/viewport/session.json`.
///
/// State rather than config: it is something the compositor writes, not
/// something the user edits.
pub fn path() -> Option<PathBuf> {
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
    Some(dir.join("session.json"))
}

/// The largest layout that will be written to disk.
///
/// The string is built by the shell from window titles and application names.
/// State that outgrows this is not a layout, and an unbounded page-supplied
/// string written to the compositor's state directory is a way to fill it up.
/// Refusing is deliberate where truncating is not: half a JSON document is
/// not a layout either, and keeping the previous one is the better failure.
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

pub fn save(state: &str) {
    if state.len() > MAX_SESSION_BYTES {
        tracing::warn!(
            "refusing to save a {} byte layout to session state (limit {MAX_SESSION_BYTES} bytes)",
            state.len()
        );
        return;
    }
    let Some(path) = path() else {
        return;
    };
    if let Err(e) = save_at(&path, state) {
        tracing::error!("saving layout to {}: {e}", path.display());
    }
}

/// The name `state` is staged under before the rename. Fixed rather than
/// unique-per-save: saves are serialised on the compositor's own thread, and a
/// leftover from a save that died is found and replaced by the next one.
fn temp_path(path: &Path) -> PathBuf {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(".tmp");
    path.with_file_name(name)
}

/// Write `state` to `path`, replacing whatever was there or keeping it.
///
/// The bound is restated here rather than only in [`save`]: this is the layer
/// that touches the disk, and a second caller (a test, a future path) must not
/// be able to write an unbounded page-supplied string past it.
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
    publish(path, |file| {
        use std::io::Write as _;
        file.write_all(state.as_bytes())
    })
}

/// Stage `fill`'s output at the temp name and rename it into place, cleaning
/// the temp up on any failure so a half-layout is never left in the state
/// directory for the next save to wonder about.
fn publish(
    path: &Path,
    fill: impl FnOnce(&mut std::fs::File) -> std::io::Result<()>,
) -> std::io::Result<()> {
    let temp = temp_path(path);
    let staged = write_durable(&temp, fill).and_then(|()| std::fs::rename(&temp, path));
    if staged.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    staged
}

/// Write a file that did not exist, all the way out to the disk.
///
/// Fail-if-exists rather than truncate: a temp left by a save that died
/// mid-write is removed and replaced rather than appended into. `sync_all`
/// before the rename is what makes the rename worth anything — rename(2)
/// orders the name change against this process's writes, but without the sync
/// the data can still be in page cache when it lands, so a power cut after a
/// *successful* save could leave the layout file renaming onto nothing.
///
/// `fill` is where the caller's bytes go; it is split out so the write itself
/// can be made to fail part way in a test, which is the case the rename
/// discipline exists for.
fn write_durable(
    path: &Path,
    fill: impl FnOnce(&mut std::fs::File) -> std::io::Result<()>,
) -> std::io::Result<()> {
    let _ = std::fs::remove_file(path);
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    options.mode(0o600);
    let mut file = options.open(path)?;
    fill(&mut file)?;
    file.sync_all()?;
    drop(file);
    // And the directory entry too, best effort: ext4 and its kin journal
    // metadata on their own schedule, and the parent's entry is the part that
    // says the new layout exists at all.
    if let Some(dir) = path.parent() {
        if let Ok(dir) = std::fs::File::open(dir) {
            let _ = dir.sync_all();
        }
    }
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

pub fn load() -> String {
    let Some(path) = path() else {
        return String::new();
    };
    load_at(&path)
}

/// The stored layout at an explicit path, or an empty string.
///
/// Split from [`load`] so the startup read can be exercised against a file the
/// test made rather than the user's real state directory.
fn load_at(path: &Path) -> String {
    match read_bounded(path) {
        Ok(contents) => {
            tracing::info!("restoring layout from {}", path.display());
            contents
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            tracing::debug!("no saved layout at {}", path.display());
            String::new()
        }
        Err(e) => {
            tracing::warn!("could not read the saved layout at {}: {e}", path.display());
            String::new()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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

    /// The saved text is what comes back, byte for byte, including the empty
    /// layout — and a session that was never written reads as empty rather than
    /// as a failure, because that is the ordinary first run.
    #[test]
    fn an_empty_session_round_trips_and_a_missing_one_reads_as_empty() {
        let dir = scratch_dir("round-trip");
        let path = dir.join("session.json");

        assert_eq!(load_at(&path), "", "a missing session is an empty one");

        // An empty layout is a layout: it must survive the save/load pair as
        // itself, not turn into the missing-file case or be refused.
        save_at(&path, "").expect("an empty session");
        assert_eq!(load_at(&path), "");

        // And a real payload comes back unchanged: the shell's own whitespace
        // and the multibyte titles it writes, with no added trailing newline.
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
        save_at(&path, r#"{"version":1}"#).expect("a session");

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
        save_at(&path, r#"{"version":1}"#).expect("a session");

        let oversized = "x".repeat(MAX_SESSION_BYTES + 1);
        let err = save_at(&path, &oversized).expect_err("a layout past the cap");
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
        assert_eq!(load_at(&path), r#"{"version":1}"#);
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
}
