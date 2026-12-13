// SPDX-License-Identifier: GPL-3.0-or-later
//
// org.freedesktop.impl.portal.Screenshot.
//
// Answering screenshot requests from desktop portals and applications.
// Whole outputs are served today; a request that asks the user to choose what
// is captured is refused rather than quietly downgraded to an output, because
// the picker lives in the compositor loop and not behind this interface.

use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};

use smithay::output::Output;
use zbus::{ObjectPath, OwnedVariant};

const RESPONSE_SUCCESS: u32 = 0;
const RESPONSE_CANCELLED: u32 = 1;
const RESPONSE_FAILED: u32 = 2;

/// A screenshot request queued for the renderer.
#[derive(Debug)]
pub struct PendingScreenshot {
    pub output: Option<Output>,
    pub window_id: Option<u32>,
    pub reply: async_channel::Sender<Result<String, String>>,
}

/// Messages from the D-Bus portal interface to the compositor loop.
#[derive(Debug)]
pub enum Message {
    Capture {
        interactive: bool,
        modal: bool,
        reply: async_channel::Sender<Result<String, String>>,
    },
}

/// What a screenshot call's options ask this interface to do.
///
/// `interactive` asks for a picker, which is not behind this method: the
/// caller wanted to choose what is captured, and answering with the whole
/// output is not the same request. `None` refuses. `modal` only qualifies the
/// picker, so it is carried when the request is answerable and ignored
/// otherwise.
///
/// The options are advisory and the portal frontend is trusted for their
/// shape, so a wrong D-Bus type reads as an absent option rather than a
/// failure.
fn capture_options(options: &HashMap<String, OwnedVariant>) -> Option<(bool, bool)> {
    let interactive = options
        .get("interactive")
        .and_then(|v| bool::try_from(v).ok())
        .unwrap_or(false);
    if interactive {
        return None;
    }
    let modal = options
        .get("modal")
        .and_then(|v| bool::try_from(v).ok())
        .unwrap_or(false);
    Some((false, modal))
}

#[derive(Clone)]
pub struct Screenshot {
    sender: smithay::reexports::calloop::channel::Sender<Message>,
    sessions: crate::screencast::portal::Sessions,
}

impl Screenshot {
    pub fn new(
        sender: smithay::reexports::calloop::channel::Sender<Message>,
        sessions: crate::screencast::portal::Sessions,
    ) -> Self {
        Self { sender, sessions }
    }
}

#[zbus::interface(name = "org.freedesktop.impl.portal.Screenshot")]
impl Screenshot {
    #[zbus(property, name = "version")]
    fn version(&self) -> u32 {
        2
    }

    async fn screenshot(
        &self,
        _handle: ObjectPath<'_>,
        _session_handle: ObjectPath<'_>,
        _app_id: &str,
        _parent_window: &str,
        options: HashMap<String, OwnedVariant>,
        #[zbus(header)] header: zbus::message::Header<'_>,
    ) -> (u32, HashMap<String, OwnedVariant>) {
        if !crate::screencast::portal::called_by_frontend(&self.sessions, "screenshot", &header) {
            return (RESPONSE_CANCELLED, HashMap::new());
        }
        let Some((interactive, modal)) = capture_options(&options) else {
            // No picker is behind this method yet. Refusing is the honest
            // answer; capturing the active output would hand the application
            // something it did not ask for.
            tracing::warn!("screenshot: refusing an interactive request with no picker to show");
            return (RESPONSE_FAILED, HashMap::new());
        };

        let (reply_tx, reply_rx) = async_channel::bounded(1);
        let msg = Message::Capture {
            interactive,
            modal,
            reply: reply_tx,
        };

        if self.sender.send(msg).is_err() {
            return (RESPONSE_FAILED, HashMap::new());
        }

        match reply_rx.recv().await {
            Ok(Ok(uri)) => {
                let mut results = HashMap::new();
                results.insert("uri".to_owned(), OwnedVariant::from(zbus::Str::from(uri)));
                (RESPONSE_SUCCESS, results)
            }
            Ok(Err(_)) => (RESPONSE_CANCELLED, HashMap::new()),
            Err(_) => (RESPONSE_FAILED, HashMap::new()),
        }
    }
}

/// A non-empty, single-component plain filename, or `None` if `name` would
/// escape its directory when joined onto it.
///
/// `Path::join` is the hazard this exists to close: handed an absolute path
/// it discards the base entirely, and handed `..` it walks up out of the
/// directory the caller meant to confine the file to — so a name like
/// `../../etc/cron.d/x` or `/etc/cron.d/x` joined onto a screenshots
/// directory lands outside it. Requiring exactly one `Normal` component
/// refuses both families, plus the empty name, `.`/`..`, and any embedded
/// separator, while still accepting every name the compositor generates
/// itself.
fn validated_filename(name: &Path) -> Option<&std::ffi::OsStr> {
    let mut components = name.components();
    let first = components.next()?;
    if !matches!(first, Component::Normal(_)) || components.next().is_some() {
        return None;
    }
    let file_name = name.file_name()?;
    if file_name.is_empty() {
        return None;
    }
    Some(file_name)
}

/// Join a [`validated_filename`] onto `dir`, refusing any name that is not a
/// single plain component. See that function for the traversal it closes.
fn join_screenshot_file(dir: &Path, name: &Path) -> Result<PathBuf, String> {
    let file_name = validated_filename(name)
        .ok_or_else(|| format!("invalid screenshot filename: {}", name.display()))?;
    Ok(dir.join(file_name))
}

/// How many suffixed names [`reserve_screenshot_path`] tries before giving
/// up: the plain name, then `-2` through this count. A name somebody else
/// planted stays planted; the screenshot simply takes the next free one.
const MAX_SCREENSHOT_COLLISIONS: usize = 100;

/// The directory named by `base`/`viewport-screenshots`, created if it is
/// missing and refused if it is there but is not a real directory.
///
/// A symlink in the leaf is the traversal this closes: a pre-planted link
/// at `$XDG_RUNTIME_DIR/viewport-screenshots` pointing at, say,
/// `~/Pictures` would otherwise receive the screenshot (and its 0600
/// creation) outside the private runtime directory. `symlink_metadata`
/// never follows the link, so the link is refused whatever it points at —
/// the same discipline the IPC socket check keeps. A genuinely missing
/// directory is created 0700; one already there as a directory is reused
/// as it is, mode and all.
pub(crate) fn ensure_screenshot_dir(base: &Path) -> Result<PathBuf, String> {
    let dir = base.join("viewport-screenshots");
    match std::fs::symlink_metadata(&dir) {
        Ok(meta) if meta.file_type().is_dir() => Ok(dir),
        Ok(meta) if meta.file_type().is_symlink() => Err(format!(
            "{}: refusing a symbolic link as the screenshot directory",
            dir.display()
        )),
        Ok(_) => Err(format!(
            "{}: the screenshot directory is not a directory",
            dir.display()
        )),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt as _;
                std::fs::DirBuilder::new()
                    .recursive(true)
                    .mode(0o700)
                    .create(&dir)
                    .map_err(|e| format!("{}: {e}", dir.display()))?;
            }
            #[cfg(not(unix))]
            {
                std::fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
            }
            Ok(dir)
        }
        Err(e) => Err(format!("{}: {e}", dir.display())),
    }
}

/// The runtime directory a screenshot lives under: `$XDG_RUNTIME_DIR` when
/// it is set, the system temp directory otherwise.
fn screenshot_base_dir() -> PathBuf {
    std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
}

/// Where a portal screenshot is written on its way to whoever asked.
///
/// Under `$XDG_RUNTIME_DIR` — the runtime directory of the user this
/// compositor is running as, 0700 on every distribution that follows the
/// spec — rather than `/tmp`: the old name was predictable from the pid and
/// the clock, and `/tmp` is walkable by everyone, which together made any
/// local user able to pre-plant or pre-read another's screenshot. Inside
/// the runtime directory nobody else can walk at all. The file is created
/// fail-if-exists and born 0600 besides, so even a directory that should
/// not be shared stays safe; see [`reserve_screenshot_path`].
///
/// A subdirectory of our own rather than the runtime directory itself, so
/// the housekeeping tick has one place to sweep and nothing else there can
/// be mistaken for litter. The directory is vetted by
/// [`ensure_screenshot_dir`] on every call: a symlink planted at the leaf
/// is refused rather than followed into wherever it points.
///
/// The filename is generated here (pid + nanosecond clock), so it carries
/// no caller input; it still goes through [`join_screenshot_file`], so the
/// join itself never trusts the name it is handed.
pub(crate) fn screenshot_temp_path() -> Result<PathBuf, String> {
    let dir = ensure_screenshot_dir(&screenshot_base_dir())?;
    let name = format!(
        "viewport-screenshot-{}-{}.png",
        std::process::id(),
        // Nanos, not millis: the file is created fail-if-exists, and two
        // screenshots asked for within the same millisecond used to be a
        // collision one of them lost.
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    );
    join_screenshot_file(&dir, Path::new(&name))
}

/// Stem/extension split for `name.png`: `("name", "png")`. A name with no
/// extension splits as `(name, "")`, so the collision suffix still lands
/// before a dot the caller adds back.
fn split_stem_extension(name: &std::ffi::OsStr) -> (&std::ffi::OsStr, &std::ffi::OsStr) {
    let path = Path::new(name);
    let stem = path.file_stem().unwrap_or(name);
    let extension = path.extension().unwrap_or_default();
    (stem, extension)
}

/// Create `path` fail-if-exists, 0600, refusing a final symlink.
///
/// `create_new` alone already refuses to follow *anything* at the leaf,
/// symlink included, but `O_NOFOLLOW` keeps the refusal explicit (and
/// matches the settings-save discipline): a link planted between the
/// existence check and the open is an error either way, never a file
/// written through.
fn create_private_file(path: &Path) -> std::io::Result<std::fs::File> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    options.open(path)
}

/// Reserve a screenshot destination in `dir` for `name`, creating it empty
/// and private, and return the path that was reserved.
///
/// The name is validated by [`validated_filename`] first, so `..`, an
/// absolute path, or any embedded separator is refused before it can
/// escape `dir`. If the plain name is taken — a file or a symlink planted
/// ahead of the pid+clock guess — the next names get a numeric suffix
/// (`name.png`, `name-2.png`, `name-3.png`, …) rather than failing the
/// screenshot: the planted name stays planted, untouched, and the capture
/// lands beside it. Only `AlreadyExists` advances the suffix; any other
/// error (a missing directory, a permission refusal) is the caller's to
/// report, immediately.
pub(crate) fn reserve_screenshot_path(dir: &Path, name: &Path) -> Result<PathBuf, String> {
    let file_name = validated_filename(name)
        .ok_or_else(|| format!("invalid screenshot filename: {}", name.display()))?;
    let (stem, extension) = split_stem_extension(file_name);
    let mut last_error = None;
    for attempt in 0..MAX_SCREENSHOT_COLLISIONS {
        let candidate_name = if attempt == 0 {
            file_name.to_os_string()
        } else {
            let mut candidate = stem.to_os_string();
            candidate.push(format!("-{}", attempt + 1));
            if !extension.is_empty() {
                candidate.push(".");
                candidate.push(extension);
            }
            candidate
        };
        let candidate = dir.join(&candidate_name);
        match create_private_file(&candidate) {
            Ok(_) => return Ok(candidate),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                last_error = Some(e);
                continue;
            }
            Err(e) => {
                return Err(format!(
                    "could not create screenshot file {}: {e}",
                    candidate.display()
                ));
            }
        }
    }
    Err(format!(
        "could not create screenshot file {}: {}",
        dir.join(file_name).display(),
        last_error.map_or_else(|| "name is taken".to_owned(), |e| e.to_string())
    ))
}

/// Write `bytes` to `path`'s sibling temporary and rename it over `path`,
/// leaving no partial file at `path` on any failure.
///
/// The temporary is a hidden sibling created fail-if-exists (0600,
/// `O_NOFOLLOW`) under its own pid+counter name, so it cannot be planted
/// ahead of the open, and the rename publishes the finished bytes in one
/// step: a caller that fails partway through never leaves a truncated
/// PNG wearing the final name. Every failure arm removes the temporary.
fn write_file_atomically(path: &Path, bytes: &[u8]) -> Result<(), String> {
    use std::io::Write as _;

    static TEMP_COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let counter = TEMP_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos() as u64)
        .unwrap_or(0);
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let stem = path
        .file_stem()
        .and_then(|name| name.to_str())
        .unwrap_or("viewport-screenshot");
    let temporary = parent.join(format!(
        ".{stem}.{}.{counter:x}-{nanos:x}.tmp",
        std::process::id()
    ));
    let written = (|| -> std::io::Result<()> {
        let mut file = create_private_file(&temporary)
            .map_err(|e| std::io::Error::new(e.kind(), format!("{}: {e}", temporary.display())))?;
        file.write_all(bytes)?;
        file.sync_all()
    })();
    if let Err(e) = written {
        let _ = std::fs::remove_file(&temporary);
        return Err(format!("writing {}: {e}", temporary.display()));
    }
    std::fs::rename(&temporary, path).map_err(|e| {
        let _ = std::fs::remove_file(&temporary);
        format!("publishing {}: {e}", path.display())
    })?;
    // The directory entry too, so the rename itself is durable.
    if let Ok(dir) = std::fs::File::open(parent) {
        let _ = dir.sync_all();
    }
    Ok(())
}

/// Write a finished PNG to a reserved screenshot destination atomically.
///
/// `path` is expected to have come from [`reserve_screenshot_path`]; the
/// write itself goes through [`write_file_atomically`], so a failure
/// anywhere leaves no file at `path` — the empty reservation is taken
/// back with it — rather than a partial screenshot under the final name.
pub(crate) fn write_screenshot_file(path: &Path, bytes: &[u8]) -> Result<(), String> {
    match write_file_atomically(path, bytes) {
        Ok(()) => Ok(()),
        Err(e) => {
            let _ = std::fs::remove_file(path);
            Err(e)
        }
    }
}

/// Whether `path` is safe for the housekeeping tick to take back: a regular
/// file (never a symlink) directly inside the screenshot directory.
///
/// The path on file is the one the compositor reserved, but by the time the
/// grace period lapses the directory has had a minute to be rearranged —
/// a screenshot replaced by a symlink must not be followed out of the
/// tree by an unconditional `remove_file`, and a path that no longer sits
/// in the screenshot directory is not this tick's to delete at all.
pub(crate) fn screenshot_path_is_reapable(path: &Path) -> bool {
    // A relative or rootless path has no directory to confine it to.
    let Some(parent) = path.parent() else {
        return false;
    };
    let Ok(dir) = ensure_screenshot_dir(&screenshot_base_dir()) else {
        return false;
    };
    if parent != dir {
        return false;
    }
    match std::fs::symlink_metadata(path) {
        Ok(meta) => meta.file_type().is_file(),
        Err(_) => false,
    }
}

/// Take back one handed-out screenshot file, if it is still ours to take.
///
/// See [`screenshot_path_is_reapable`] for what "ours" means; a path that
/// fails the check is simply left where it lies. A file that is already
/// gone is gone, and reports success rather than an error: the tick that
/// calls this says other failures once and does not retry them, and a
/// missing file is not a failure worth a warning.
pub(crate) fn remove_screenshot_file(path: &Path) -> Result<(), String> {
    if !screenshot_path_is_reapable(path) {
        // `symlink_metadata` failing with NotFound is the already-gone arm
        // above; anything else that fails the check (a symlink swapped in
        // during the grace window, a path outside the directory) is a
        // refusal, and the file is left exactly where it lies.
        if std::fs::symlink_metadata(path).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
        {
            return Ok(());
        }
        return Err(format!(
            "refusing to remove {}: not a screenshot file in the screenshot directory",
            path.display()
        ));
    }
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!("{}: {e}", path.display())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn options(entries: &[(&str, OwnedVariant)]) -> HashMap<String, OwnedVariant> {
        entries
            .iter()
            .map(|(key, value)| ((*key).to_owned(), value.clone()))
            .collect()
    }

    #[test]
    fn an_interactive_request_is_refused_rather_than_downgraded() {
        // The caller asked to choose; the whole output is not that request.
        assert_eq!(
            capture_options(&options(&[("interactive", OwnedVariant::from(true))])),
            None
        );
        assert_eq!(
            capture_options(&options(&[
                ("interactive", OwnedVariant::from(true)),
                ("modal", OwnedVariant::from(true)),
            ])),
            None
        );
    }

    #[test]
    fn a_plain_or_modal_request_is_an_output_capture() {
        assert_eq!(capture_options(&HashMap::new()), Some((false, false)));
        assert_eq!(
            capture_options(&options(&[("modal", OwnedVariant::from(true))])),
            Some((false, true))
        );
    }

    #[test]
    fn a_wrongly_typed_option_is_ignored_like_a_missing_one() {
        // Advisory options; a non-bool must not read as "interactive".
        assert_eq!(
            capture_options(&options(&[("interactive", OwnedVariant::from(1u32))])),
            Some((false, false))
        );
    }

    /// A unique scratch directory under the system temp dir, removed on
    /// drop. `label` separates the tests' trees; the pid and a nanosecond
    /// stamp separate concurrent runs of the same test.
    struct ScratchDir(PathBuf);

    impl ScratchDir {
        fn new(label: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "viewport-screenshot-{label}-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_nanos()
            ));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).expect("scratch dir");
            Self(dir)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for ScratchDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// A plain generated name joins cleanly, and its reservation lands in
    /// the directory named for it — the baseline every refusal below is
    /// measured against.
    #[test]
    fn a_plain_filename_reserves_a_private_file_in_the_directory() {
        let scratch = ScratchDir::new("plain");
        let dir = scratch.path().join("shots");
        std::fs::create_dir_all(&dir).expect("shots dir");

        let reserved = reserve_screenshot_path(&dir, Path::new("viewport-screenshot-1-2.png"))
            .expect("plain name reserves");
        assert_eq!(reserved, dir.join("viewport-screenshot-1-2.png"));
        let meta = std::fs::symlink_metadata(&reserved).expect("reserved file exists");
        assert!(meta.file_type().is_file(), "reservation is a regular file");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            assert_eq!(
                meta.permissions().mode() & 0o777,
                0o600,
                "reservation is born private"
            );
        }
    }

    /// `..` and an absolute path are the traversal `Path::join` hands
    /// through untouched — the absolute one discards the base, the `..`
    /// one walks out of it. Both must be refused before anything is
    /// created, and nothing may appear outside the directory.
    #[test]
    fn traversal_and_absolute_names_are_refused() {
        let scratch = ScratchDir::new("traversal");
        let dir = scratch.path().join("shots");
        std::fs::create_dir_all(&dir).expect("shots dir");

        for name in [
            "../escape.png",
            "..",
            "../../etc/cron.d/x",
            "/etc/cron.d/x",
            "sub/dir.png",
            "",
            ".",
        ] {
            let joined = join_screenshot_file(&dir, Path::new(name));
            assert!(joined.is_err(), "{name:?} must not join onto the directory");
            let reserved = reserve_screenshot_path(&dir, Path::new(name));
            assert!(reserved.is_err(), "{name:?} must not reserve a file");
        }

        // Nothing escaped: the parent holds only the (empty) shots dir.
        let mut entries: Vec<_> = std::fs::read_dir(scratch.path())
            .expect("scratch readable")
            .map(|entry| entry.expect("entry").file_name())
            .collect();
        entries.sort();
        assert_eq!(
            entries,
            vec![std::ffi::OsString::from("shots")],
            "no traversal file was created outside the directory"
        );
        assert_eq!(
            std::fs::read_dir(&dir).expect("shots readable").count(),
            0,
            "no refused name reserved a file inside either"
        );
    }

    /// The directory the screenshot lands in is vetted before it is
    /// trusted: a symlink pre-planted at the leaf (pointing at a real
    /// directory the attacker chose) is refused, never followed — and a
    /// regular file at the leaf is refused too. A genuinely missing
    /// directory is created, private.
    #[cfg(unix)]
    #[test]
    fn a_symlinked_screenshot_directory_is_refused() {
        use std::os::unix::fs::symlink;

        let scratch = ScratchDir::new("dirlink");
        let base = scratch.path().join("base");
        let elsewhere = scratch.path().join("elsewhere");
        std::fs::create_dir_all(&base).expect("base dir");
        std::fs::create_dir_all(&elsewhere).expect("elsewhere dir");
        symlink(&elsewhere, base.join("viewport-screenshots")).expect("plant link");

        let err =
            ensure_screenshot_dir(&base).expect_err("a symlinked screenshot directory is refused");
        assert!(
            err.contains("symbolic link"),
            "refusal names the symlink: {err}"
        );
        // The link target received nothing.
        assert_eq!(
            std::fs::read_dir(&elsewhere)
                .expect("elsewhere readable")
                .count(),
            0,
            "nothing was written through the link"
        );

        // A regular file at the leaf is not a directory either.
        let file_base = scratch.path().join("file-base");
        std::fs::create_dir_all(&file_base).expect("file base dir");
        std::fs::write(file_base.join("viewport-screenshots"), b"not a dir").expect("leaf file");
        assert!(
            ensure_screenshot_dir(&file_base).is_err(),
            "a regular file at the leaf is refused"
        );

        // Missing entirely: created, 0700.
        let fresh_base = scratch.path().join("fresh-base");
        std::fs::create_dir_all(&fresh_base).expect("fresh base dir");
        let dir = ensure_screenshot_dir(&fresh_base).expect("missing directory is created");
        assert_eq!(dir, fresh_base.join("viewport-screenshots"));
        let meta = std::fs::symlink_metadata(&dir).expect("created dir exists");
        assert!(meta.file_type().is_dir());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            assert_eq!(meta.permissions().mode() & 0o777, 0o700);
        }
    }

    /// A destination directory that does not exist is an error to report,
    /// not a name to silently re-root: reserving into one refuses, and
    /// creates nothing.
    #[test]
    fn a_missing_destination_directory_is_an_error() {
        let scratch = ScratchDir::new("missing");
        let missing = scratch.path().join("never-made");

        let err = reserve_screenshot_path(&missing, Path::new("shot.png"))
            .expect_err("a missing directory refuses");
        assert!(
            err.contains("could not create screenshot file"),
            "error says what failed: {err}"
        );
        assert!(
            !missing.exists(),
            "the missing directory was not created as a side effect"
        );
    }

    /// A name already taken — by a file, or by a symlink planted ahead of
    /// the pid+clock guess — gets the next suffixed name instead of
    /// failing the screenshot, and the taken name is left untouched.
    #[cfg(unix)]
    #[test]
    fn a_collision_takes_the_next_suffixed_name() {
        use std::os::unix::fs::symlink;

        let scratch = ScratchDir::new("collision");
        let dir = scratch.path().join("shots");
        std::fs::create_dir_all(&dir).expect("shots dir");

        // Plain name taken by a regular file: the capture lands at -2,
        // the planted file keeps its bytes.
        std::fs::write(dir.join("shot.png"), b"planted").expect("planted file");
        let reserved = reserve_screenshot_path(&dir, Path::new("shot.png"))
            .expect("collision reserves the next name");
        assert_eq!(reserved, dir.join("shot-2.png"));
        assert_eq!(
            std::fs::read(dir.join("shot.png")).expect("planted file intact"),
            b"planted".to_vec()
        );

        // Plain name taken by a symlink: never followed, never replaced —
        // the capture lands at -2 and the link's target keeps its bytes.
        let victim = scratch.path().join("victim.png");
        std::fs::write(&victim, b"victim").expect("victim file");
        symlink(&victim, dir.join("linked.png")).expect("planted link");
        let reserved = reserve_screenshot_path(&dir, Path::new("linked.png"))
            .expect("symlink collision reserves the next name");
        assert_eq!(reserved, dir.join("linked-2.png"));
        assert_eq!(
            std::fs::read(&victim).expect("victim intact"),
            b"victim".to_vec()
        );
        assert!(
            std::fs::symlink_metadata(dir.join("linked.png"))
                .expect("link intact")
                .file_type()
                .is_symlink(),
            "the planted link was not replaced"
        );
    }

    /// A link planted at the reserved name *after* the reservation is
    /// replaced, never followed: the publish is a rename onto the name, so
    /// the directory entry is swapped and the link's target keeps its
    /// bytes. This is the window `create_new` alone does not close —
    /// reserving and writing are separate steps.
    #[cfg(unix)]
    #[test]
    fn a_link_planted_after_reservation_is_replaced_not_followed() {
        use std::os::unix::fs::symlink;

        let scratch = ScratchDir::new("swap");
        let dir = scratch.path().join("shots");
        std::fs::create_dir_all(&dir).expect("shots dir");

        let reserved = reserve_screenshot_path(&dir, Path::new("shot.png")).expect("reservation");
        std::fs::remove_file(&reserved).expect("reservation taken back");
        let victim = scratch.path().join("victim.png");
        std::fs::write(&victim, b"victim").expect("victim file");
        symlink(&victim, &reserved).expect("planted link");

        write_screenshot_file(&reserved, b"\x89PNG whole").expect("publish succeeds");

        assert_eq!(
            std::fs::read(&victim).expect("victim intact"),
            b"victim".to_vec(),
            "the link was not followed"
        );
        let meta = std::fs::symlink_metadata(&reserved).expect("published file exists");
        assert!(
            meta.file_type().is_file(),
            "the link was replaced by a file"
        );
        assert_eq!(
            std::fs::read(&reserved).expect("published file readable"),
            b"\x89PNG whole".to_vec()
        );
    }

    /// Every suffixed name being taken is a failure to report, naming the
    /// plain name it could not have — not a silent write over somebody
    /// else's file, and not an endless search.
    #[test]
    fn exhausting_every_collision_reports_the_taken_name() {
        let scratch = ScratchDir::new("exhausted");
        let dir = scratch.path().join("shots");
        std::fs::create_dir_all(&dir).expect("shots dir");

        let occupied: Vec<_> = (0..MAX_SCREENSHOT_COLLISIONS)
            .map(|attempt| {
                let name = if attempt == 0 {
                    "shot.png".to_owned()
                } else {
                    format!("shot-{}.png", attempt + 1)
                };
                std::fs::write(dir.join(&name), b"planted").expect("planted file");
                name
            })
            .collect();

        let err = reserve_screenshot_path(&dir, Path::new("shot.png"))
            .expect_err("a full directory of collisions is an error");
        assert!(
            err.contains("could not create screenshot file") && err.contains("shot.png"),
            "the error names the plain name it could not have: {err}"
        );
        // Every planted name survived untouched.
        for name in occupied {
            assert_eq!(
                std::fs::read(dir.join(&name)).expect("planted file intact"),
                b"planted".to_vec(),
                "{name} was left alone"
            );
        }
    }

    /// A failed write publishes nothing: the reserved destination is taken
    /// back with the failure, so no partial PNG survives under the final
    /// name — and no sibling temporary is left behind either.
    #[test]
    fn a_failed_write_leaves_no_partial_file() {
        let scratch = ScratchDir::new("partial");
        let dir = scratch.path().join("shots");
        std::fs::create_dir_all(&dir).expect("shots dir");

        let reserved = reserve_screenshot_path(&dir, Path::new("shot.png")).expect("reservation");
        // The destination's parent vanishes between reserving and writing:
        // the publish cannot happen, and the reservation goes with it.
        let gone = dir.join("gone");
        std::fs::create_dir_all(&gone).expect("gone dir");
        let doomed = reserve_screenshot_path(&gone, Path::new("shot.png")).expect("reservation");
        std::fs::remove_dir_all(&gone).expect("gone dir removed");

        let err = write_screenshot_file(&doomed, b"\x89PNG partial")
            .expect_err("writing into a vanished directory fails");
        assert!(!err.is_empty(), "the failure is described: {err}");
        assert!(
            !doomed.exists(),
            "no partial file remains at the reserved destination"
        );

        // And the healthy reservation publishes its bytes whole.
        write_screenshot_file(&reserved, b"\x89PNG whole").expect("publish succeeds");
        assert_eq!(
            std::fs::read(&reserved).expect("published file readable"),
            b"\x89PNG whole".to_vec()
        );
        let leftovers: Vec<_> = std::fs::read_dir(&dir)
            .expect("shots readable")
            .map(|entry| entry.expect("entry").file_name())
            .collect();
        assert_eq!(
            leftovers,
            vec![std::ffi::OsString::from("shot.png")],
            "no sibling temporary survives a publish"
        );
    }

    /// The housekeeping tick only takes back files that are still ours:
    /// a regular file in the screenshot directory, never a symlink swapped
    /// in during the grace window, and never a path outside the directory.
    /// An already-gone file is not an error.
    #[cfg(unix)]
    #[test]
    fn reap_refuses_symlinks_and_paths_outside_the_directory() {
        use std::os::unix::fs::symlink;

        // The confinement is checked against the real screenshot directory
        // (`$XDG_RUNTIME_DIR/viewport-screenshots`), so the fixtures live
        // there; the outside-the-directory file lives in a scratch tree.
        let scratch = ScratchDir::new("reap");
        let dir =
            ensure_screenshot_dir(&screenshot_base_dir()).expect("screenshot directory is real");
        let owned = dir.join(format!(
            "viewport-screenshot-reap-owned-{}.png",
            std::process::id()
        ));
        let swapped = dir.join(format!(
            "viewport-screenshot-reap-swapped-{}.png",
            std::process::id()
        ));
        let victim = scratch.path().join("victim.png");
        std::fs::write(&victim, b"victim").expect("victim file");

        // A genuine screenshot file in the directory is reapable.
        std::fs::write(&owned, b"owned").expect("owned file");
        assert!(screenshot_path_is_reapable(&owned));
        remove_screenshot_file(&owned).expect("owned file removed");
        assert!(!owned.exists(), "the owned file is gone");

        // Already gone is gone, quietly.
        remove_screenshot_file(&owned).expect("already gone is not an error");

        // A symlink swapped in under a handed-out name is left alone, and
        // its target keeps its bytes.
        symlink(&victim, &swapped).expect("planted link");
        assert!(!screenshot_path_is_reapable(&swapped));
        assert!(
            remove_screenshot_file(&swapped).is_err(),
            "symlink is refused"
        );
        assert_eq!(
            std::fs::read(&victim).expect("victim intact"),
            b"victim".to_vec()
        );
        assert!(
            std::fs::symlink_metadata(&swapped)
                .expect("link intact")
                .file_type()
                .is_symlink(),
            "the swapped-in link survives the tick"
        );
        let _ = std::fs::remove_file(&swapped);

        // A regular file outside the screenshot directory is not the
        // tick's to delete, wherever it sits.
        let outside = scratch.path().join("outside.png");
        std::fs::write(&outside, b"outside").expect("outside file");
        assert!(!screenshot_path_is_reapable(&outside));
        assert!(remove_screenshot_file(&outside).is_err());
        assert_eq!(
            std::fs::read(&outside).expect("outside file intact"),
            b"outside".to_vec()
        );
    }

    /// A header for a call to this interface, from `sender` if one is named.
    ///
    /// The bus stamps the real one on when a message arrives; building the
    /// message here is what lets these tests say who is calling without a bus.
    /// It leaks so the header can borrow from it for `'static`, as
    /// `notification.rs`'s tests do.
    fn header(sender: Option<&str>) -> zbus::message::Header<'static> {
        let mut builder =
            zbus::Message::method_call("/org/freedesktop/portal/desktop", "Screenshot");
        if let Some(sender) = sender {
            builder = builder.sender(sender);
        }
        let message = builder.build(&()).expect("a message to hang a header off");
        Box::leak(Box::new(message)).header()
    }

    /// The object as it is served, and the other end of the channel the
    /// compositor loop reads its requests from.
    fn interface(
        frontend: Option<&str>,
    ) -> (
        Screenshot,
        smithay::reexports::calloop::channel::Channel<Message>,
    ) {
        let (sender, channel) = smithay::reexports::calloop::channel::channel();
        let sessions: crate::screencast::portal::Sessions = Default::default();
        if let Some(frontend) = frontend {
            sessions
                .lock()
                .expect("the frontend table is not poisoned")
                .frontend_is(frontend);
        }
        (Screenshot::new(sender, sessions), channel)
    }

    fn path(name: &str) -> ObjectPath<'static> {
        ObjectPath::try_from(name.to_owned()).expect("a well-formed object path")
    }

    /// Call the D-Bus method the way zbus would, on this thread.
    fn call(
        interface: &Screenshot,
        sender: Option<&str>,
        options: HashMap<String, OwnedVariant>,
    ) -> (u32, HashMap<String, OwnedVariant>) {
        crate::dbus::sync::block_on(interface.screenshot(
            path("/org/freedesktop/portal/desktop"),
            path("/org/freedesktop/portal/desktop/session/1_1/app"),
            "app",
            "",
            options,
            header(sender),
        ))
    }

    /// The compositor end: take the queued request, and answer it — or, with
    /// `None`, drop it unanswered, which is what a request dropped because its
    /// output went away does.
    fn compositor(
        channel: smithay::reexports::calloop::channel::Channel<Message>,
        answer: Option<Result<String, String>>,
    ) -> std::thread::JoinHandle<()> {
        std::thread::spawn(move || {
            let Message::Capture { reply, .. } =
                channel.recv().expect("the interface queues a capture");
            if let Some(answer) = answer {
                let _ = reply.try_send(answer);
            }
        })
    }

    /// Nothing on the session bus but the portal frontend may ask this
    /// compositor for a screen — and a call that is refused must not reach the
    /// compositor loop, even as a request it would then have to answer.
    #[test]
    fn a_call_from_anyone_but_the_frontend_is_refused_without_asking_the_compositor() {
        let options = || HashMap::new();
        for frontend in [Some(":1.42"), None] {
            for sender in [Some(":1.9"), None] {
                if frontend == sender {
                    continue;
                }
                let (interface, channel) = interface(frontend);
                let (code, results) = call(&interface, sender, options());
                assert_eq!(
                    code, RESPONSE_CANCELLED,
                    "a call from {sender:?} with the frontend at {frontend:?} is refused"
                );
                assert!(results.is_empty(), "a refusal carries no result");
                assert!(
                    channel.try_recv().is_err(),
                    "a refused call never becomes a request to answer"
                );
            }
        }
    }

    /// The picker this method cannot show is refused at the interface too: it
    /// is the caller's request for something else, not a capture of an output
    /// that happens to be there.
    #[test]
    fn an_interactive_call_is_failed_without_asking_the_compositor() {
        let (interface, channel) = interface(Some(":1.42"));
        let (code, results) = call(
            &interface,
            Some(":1.42"),
            options(&[("interactive", OwnedVariant::from(true))]),
        );
        assert_eq!(code, RESPONSE_FAILED);
        assert!(results.is_empty());
        assert!(channel.try_recv().is_err());
    }

    /// The ordinary call: the compositor captures the screen and answers with
    /// the file it wrote, which the interface passes back as `uri`.
    #[test]
    fn a_served_capture_is_a_success_carrying_the_uri() {
        let (interface, channel) = interface(Some(":1.42"));
        let uri = "file:///run/user/1000/viewport-screenshots/shot.png".to_owned();
        let answered = compositor(channel, Some(Ok(uri.clone())));

        let (code, results) = call(&interface, Some(":1.42"), HashMap::new());
        answered.join().expect("the compositor side answered");

        assert_eq!(code, RESPONSE_SUCCESS);
        let returned = results
            .get("uri")
            .and_then(|value| <&str>::try_from(value).ok())
            .unwrap_or_default()
            .to_owned();
        assert_eq!(returned, uri);
    }

    /// A request that is dropped before it is answered — an output unplugged
    /// between the ask and its render pass is the case in the compositor —
    /// closes the reply channel, and the caller is told the capture failed
    /// rather than left waiting on a call that will never return.
    #[test]
    fn a_dropped_capture_is_a_failure_and_not_a_hang() {
        let (interface, channel) = interface(Some(":1.42"));
        let dropped = compositor(channel, None);

        let (code, results) = call(&interface, Some(":1.42"), HashMap::new());
        dropped.join().expect("the compositor side ran");

        assert_eq!(code, RESPONSE_FAILED);
        assert!(results.is_empty());
    }

    /// An error the compositor reports reads as a cancellation on the wire.
    /// This is the interface's existing mapping, pinned so that a change to
    /// either outcome is deliberate rather than accidental.
    #[test]
    fn a_capture_the_compositor_could_not_take_is_a_cancellation() {
        let (interface, channel) = interface(Some(":1.42"));
        let refused = compositor(
            channel,
            Some(Err("could not write screenshot file".to_owned())),
        );

        let (code, results) = call(&interface, Some(":1.42"), HashMap::new());
        refused.join().expect("the compositor side answered");

        assert_eq!(code, RESPONSE_CANCELLED);
        assert!(results.is_empty());
    }
}
