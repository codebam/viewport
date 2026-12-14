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

/// How many portal screenshot requests may wait for a frame at once.
///
/// A queued request holds its reply channel, and with it the application's
/// open D-Bus call, until a render pass reads an output back for it. The door
/// has no flow control: an application asking in a loop, or one that never
/// takes its answer, would otherwise leave one entry on the vector per call
/// for as long as it kept asking. Eight is the bound this tree already puts on
/// queued screencopies, image-capture frames and encoders, and a request past
/// it is refused now — the portal hears a failure rather than waiting behind a
/// backlog nobody will look at.
pub const MAX_PENDING_SCREENSHOTS: usize = 8;

/// How long a portal screenshot request may wait for a frame.
///
/// Both sides of the channel use this number. The compositor drops a request
/// that has waited this long, on the housekeeping tick that also reaps the
/// ones whose output is gone (see `ViewportState::reap_pending_screenshots`),
/// which closes the reply channel and ends the application's call; and the
/// call stops waiting by itself at the same deadline, so a compositor that has
/// stopped ticking — a read-back that never returns, a GPU that stopped
/// answering — still answers the portal instead of holding the call for the
/// rest of the session. Ten seconds is two rounds of the encoder budget at
/// 4K: generous for a capture pass that is merely slow, short enough to be an
/// answer.
pub const SCREENSHOT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// A screenshot request queued for the renderer.
#[derive(Debug)]
pub struct PendingScreenshot {
    pub output: Option<Output>,
    pub window_id: Option<u32>,
    pub reply: async_channel::Sender<Result<String, String>>,
    /// When it was queued, so the housekeeping tick can expire it. See
    /// [`SCREENSHOT_TIMEOUT`].
    pub queued_at: std::time::Instant,
}

impl PendingScreenshot {
    /// Whether this request has waited out [`SCREENSHOT_TIMEOUT`] by `now`.
    pub fn has_expired(&self, now: std::time::Instant) -> bool {
        now.saturating_duration_since(self.queued_at) >= SCREENSHOT_TIMEOUT
    }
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

/// A deadline that lapses after a fixed wait, fired by one shared thread.
///
/// The bus side has no clock to wait on. zbus drives its executor with a
/// reactor of its own and hands out no timer, the compositor's own loop is
/// exactly the thing the deadline is there in case of, and a thread that
/// blocked on the reply would stop the executor answering anything else — the
/// note on `async-channel` in `Cargo.toml` is why that matters. So waiting for
/// a bounded time needs something that can sleep, and one thread for the whole
/// process does it: each wait says when it is due, and the thread sleeps until
/// the earliest deadline in that set.
struct Deadline {
    /// Sends once, when the deadline lapses.
    expiry: async_channel::Receiver<()>,
    /// Held only when no clock thread took the job, so that a closed channel
    /// is not mistaken for a deadline that has already passed. Never read.
    _unscheduled: Option<async_channel::Sender<()>>,
}

impl Deadline {
    fn after(timeout: std::time::Duration) -> Self {
        let (sender, expiry) = async_channel::bounded(1);
        let job = (std::time::Instant::now() + timeout, sender.clone());
        match clock().map(|clock| clock.send(job)) {
            Some(Ok(())) => Self {
                expiry,
                _unscheduled: None,
            },
            // The thread would not start. There is no local deadline then, and
            // the compositor's own expiry — the same number, see
            // `SCREENSHOT_TIMEOUT` — is what answers the call.
            _ => Self {
                expiry,
                _unscheduled: Some(sender),
            },
        }
    }
}

/// A registered deadline: when it is due, and where to wake.
type DeadlineJob = (std::time::Instant, async_channel::Sender<()>);

/// The process's deadline thread, started on the first wait that needs one.
fn clock() -> Option<&'static std::sync::mpsc::Sender<DeadlineJob>> {
    static CLOCK: std::sync::OnceLock<Option<std::sync::mpsc::Sender<DeadlineJob>>> =
        std::sync::OnceLock::new();
    CLOCK
        .get_or_init(|| {
            let (commands, jobs) = std::sync::mpsc::channel();
            std::thread::Builder::new()
                .name("portal-screenshot-clock".to_owned())
                .spawn(move || fire_deadlines(jobs))
                .ok()
                .map(|_| commands)
        })
        .as_ref()
}

/// Sleep until the earliest registered deadline and wake every wait that is
/// due, for the life of the process.
///
/// The registry's sender lives in a `OnceLock`, so it never closes and this
/// loop never ends on its own. With nothing registered it blocks rather than
/// polls: a desktop that takes no screenshots should not have a thread waking
/// up to say so.
fn fire_deadlines(jobs: std::sync::mpsc::Receiver<DeadlineJob>) {
    let mut due: std::collections::BTreeMap<std::time::Instant, Vec<async_channel::Sender<()>>> =
        std::collections::BTreeMap::new();
    loop {
        let now = std::time::Instant::now();
        // Everything at or before `now` first, in deadline order — a wake that
        // is late is still a wake, and one for a call that has since been
        // answered lands on a dropped channel and is ignored.
        while let Some(&at) = due.keys().next() {
            if at > now {
                break;
            }
            for wake in due.remove(&at).into_iter().flatten() {
                let _ = wake.try_send(());
            }
        }
        let job = match due.keys().next() {
            Some(&at) => jobs.recv_timeout(at.saturating_duration_since(std::time::Instant::now())),
            None => jobs
                .recv()
                .map_err(|_| std::sync::mpsc::RecvTimeoutError::Disconnected),
        };
        match job {
            Ok((at, wake)) => due.entry(at).or_default().push(wake),
            // The earliest deadline came due: the top of the loop fires it.
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return,
        }
    }
}

/// What waiting on a screenshot reply produced.
enum Answer {
    /// The compositor answered. The inner error is the reply channel closing
    /// under the wait, which is how a request the compositor dropped —
    /// expired, or waiting on an output that went away — comes back.
    Replied(Result<Result<String, String>, async_channel::RecvError>),
    /// [`SCREENSHOT_TIMEOUT`] lapsed with no answer, so nothing is coming.
    Expired,
}

/// Wait for the compositor's answer, for no longer than [`SCREENSHOT_TIMEOUT`].
async fn await_answer(
    reply: &async_channel::Receiver<Result<String, String>>,
    deadline: &Deadline,
) -> Answer {
    use std::future::Future as _;

    let mut answered = std::pin::pin!(reply.recv());
    let mut expired = std::pin::pin!(deadline.expiry.recv());
    std::future::poll_fn(|cx| {
        if let std::task::Poll::Ready(answer) = answered.as_mut().poll(cx) {
            return std::task::Poll::Ready(Answer::Replied(answer));
        }
        if expired.as_mut().poll(cx).is_ready() {
            return std::task::Poll::Ready(Answer::Expired);
        }
        std::task::Poll::Pending
    })
    .await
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

        // The compositor answers from the loop that draws, and that loop is
        // the reason this wait has a deadline: a capture pass that never
        // finishes would otherwise leave the application's call open for the
        // rest of the session. The compositor expires the same request on its
        // own tick — see `SCREENSHOT_TIMEOUT` — so whichever side gets there
        // first, the answer is a failed capture and never a promise.
        let deadline = Deadline::after(SCREENSHOT_TIMEOUT);
        match await_answer(&reply_rx, &deadline).await {
            // A named answer goes through `portal_response`, which keeps the
            // uri on success and answers a failure with RESPONSE_FAILED plus a
            // `tracing::warn!` of the reason it carries. There is no picker
            // behind this method, so no named reason is the user cancelling.
            Answer::Replied(Ok(answer)) => portal_response(answer),
            // The channel closed without a named answer: the request was
            // reaped because the output it waited on went away or was powered
            // off (`reap_pending_screenshots`), or the compositor loop
            // stopped. There is no reason string to log, but it is still a
            // failure.
            Answer::Replied(Err(_)) => (RESPONSE_FAILED, HashMap::new()),
            Answer::Expired => {
                tracing::warn!(
                    "screenshot: the compositor did not answer within {SCREENSHOT_TIMEOUT:?}"
                );
                (RESPONSE_FAILED, HashMap::new())
            }
        }
    }
}

/// The portal answer for a capture the compositor finished with.
///
/// `Err` carries the reason the capture could not be served: a locked
/// session, the encoder budget, a failed read-back, a directory or file the
/// screenshot could not be written to. None of those is a user's
/// cancellation — there is no picker behind this method for the user to say
/// no to — so reporting them as `RESPONSE_CANCELLED` told the application
/// the user had declined and left the actual reason nowhere at all. A
/// failure plus the reason that caused it is the honest pair.
fn portal_response(reply: Result<String, String>) -> (u32, HashMap<String, OwnedVariant>) {
    match reply {
        Ok(uri) => {
            let mut results = HashMap::new();
            results.insert("uri".to_owned(), OwnedVariant::from(zbus::Str::from(uri)));
            (RESPONSE_SUCCESS, results)
        }
        Err(reason) => {
            tracing::warn!("screenshot: {reason}");
            (RESPONSE_FAILED, HashMap::new())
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

/// The leaf under `base` that screenshots and the temporaries they are
/// published through live in, whether or not it exists yet.
fn screenshot_dir(base: &Path) -> PathBuf {
    base.join("viewport-screenshots")
}

/// The directory named by `base`/`viewport-screenshots`, created if it is
/// missing and refused if it is there but is not a real directory.
///
/// A symlink in the leaf is the traversal this closes: a pre-planted link
/// at `$XDG_RUNTIME_DIR/viewport-screenshots` pointing at, say,
/// `~/Pictures` would otherwise receive the screenshot (and its 0600
/// creation) outside the private runtime directory. `symlink_metadata`
/// never follows the link, so the link is refused whatever it points at —
/// the same discipline the IPC socket check keeps. A genuinely missing
/// directory is created 0700.
///
/// An existing directory is reused only when it is the one this code would
/// have made: [`vet_screenshot_leaf`] runs on every call, so a leaf another
/// user planted — which the shared temp directory, the fallback base,
/// allows — or one any group or other can reach is refused rather than
/// adopted. The leaf is vetted again after a create, because `DirBuilder`
/// silently reuses a directory that appeared between the stat and the
/// create: the decision has to be the same either way.
pub(crate) fn ensure_screenshot_dir(base: &Path) -> Result<PathBuf, String> {
    let dir = screenshot_dir(base);
    match std::fs::symlink_metadata(&dir) {
        Ok(meta) => vet_screenshot_leaf(&dir, &meta)?,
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
            let meta =
                std::fs::symlink_metadata(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
            vet_screenshot_leaf(&dir, &meta)?;
        }
        Err(e) => return Err(format!("{}: {e}", dir.display())),
    }
    Ok(dir)
}

/// Refuse anything at the screenshot leaf that would not be a private
/// directory of this user: a symlink (never followed), a non-directory, a
/// directory owned by somebody else, or one with any group/other access.
///
/// The mode check is what makes the temp-directory fallback safe. That base
/// is world-writable, so another local user can create
/// `<tmp>/viewport-screenshots` ahead of us; without the check the capture
/// would be written into a directory they control. Group/other access is
/// refused wholesale rather than only the write bits: a 0755 leaf already
/// leaks the screenshot names, and the directory created here is 0700.
fn vet_screenshot_leaf(dir: &Path, meta: &std::fs::Metadata) -> Result<(), String> {
    if meta.file_type().is_symlink() {
        return Err(format!(
            "{}: refusing a symbolic link as the screenshot directory",
            dir.display()
        ));
    }
    if !meta.file_type().is_dir() {
        return Err(format!(
            "{}: the screenshot directory is not a directory",
            dir.display()
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        if let Some(reason) = existing_dir_violation(meta.uid(), meta.mode()) {
            return Err(format!(
                "{}: the screenshot directory is {reason}",
                dir.display()
            ));
        }
    }
    Ok(())
}

/// Why an existing directory is not one this process may write screenshots
/// into, or `None` when it is: it has to be owned by us and closed to group
/// and other — exactly the mode the directory is created with.
///
/// Split out from [`vet_screenshot_leaf`] so both properties are testable
/// without a directory owned by another user, which a test cannot create.
#[cfg(unix)]
fn existing_dir_violation(uid: u32, mode: u32) -> Option<String> {
    let euid = unsafe { libc::geteuid() };
    if uid != euid {
        return Some(format!("owned by uid {uid}, not uid {euid}"));
    }
    let mode = mode & 0o777;
    if mode & 0o077 != 0 {
        return Some(format!("mode {mode:04o}, not private to uid {euid}"));
    }
    None
}

/// The runtime directory a screenshot lives under: `$XDG_RUNTIME_DIR` when it
/// names an absolute path, the system temp directory when it is unset.
///
/// An empty or relative value is refused rather than joined onto. As an empty
/// string the base makes `base.join("viewport-screenshots")` a *relative*
/// path, so the "confined" directory would really be created under whatever
/// working directory the compositor was started in — and any other relative
/// value does the same. Neither is the private per-user runtime directory the
/// confinement in [`screenshot_temp_path`] assumes. Substituting the temp
/// directory instead would hide a broken environment and move the screenshot
/// into the shared place this module avoids, so the caller reports the
/// refusal.
fn screenshot_base_dir() -> Result<PathBuf, String> {
    base_dir_from(
        std::env::var_os("XDG_RUNTIME_DIR").as_deref(),
        &std::env::temp_dir(),
    )
}

/// [`screenshot_base_dir`]'s decision, split out so it is testable without
/// mutating the process environment that the other tests in this binary
/// share.
fn base_dir_from(
    xdg_runtime_dir: Option<&std::ffi::OsStr>,
    temp_dir: &Path,
) -> Result<PathBuf, String> {
    let (name, base) = match xdg_runtime_dir {
        None => ("the system temp directory", temp_dir),
        Some(value) if value.is_empty() => {
            return Err("XDG_RUNTIME_DIR is empty; refusing a screenshot directory \
                        relative to the working directory"
                .to_owned())
        }
        Some(value) => ("XDG_RUNTIME_DIR", Path::new(value)),
    };
    if !base.is_absolute() {
        return Err(format!(
            "{name} is {}, not an absolute path",
            base.display()
        ));
    }
    Ok(base.to_path_buf())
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
    let dir = ensure_screenshot_dir(&screenshot_base_dir()?)?;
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

/// The `file:` URI naming an on-disk screenshot.
///
/// The portal hands this back to the requesting application, which opens the
/// URI rather than the path it stands for — so the path's bytes have to be
/// escaped the way a URI requires, not pasted in. `Path::display` is not a
/// URI: a runtime directory holding a space or `#` (the fragment separator
/// truncates the path at it), a `%` (the receiver reads the next two bytes as
/// an escape), or a byte that is not UTF-8 at all (`display` flattens it to
/// U+FFFD, which names a different file) each produced something the
/// application could not open while the reply still reported the screenshot
/// as a success. Everything outside RFC 3986's unreserved set is
/// percent-encoded, and `/` stays the separator it is.
pub(crate) fn screenshot_uri(path: &Path) -> String {
    use std::os::unix::ffi::OsStrExt as _;

    // From `OsStr`'s bytes, not from `display`: a name that is not UTF-8 is
    // encoded as the bytes it actually is, and stays the file it names.
    let bytes = path.as_os_str().as_bytes();
    let mut uri = String::with_capacity("file://".len() + bytes.len());
    uri.push_str("file://");
    for &byte in bytes {
        match byte {
            // RFC 3986 unreserved, plus the separator the path is made of.
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' | b'/' => {
                uri.push(char::from(byte));
            }
            _ => {
                const HEX: &[u8; 16] = b"0123456789ABCDEF";
                uri.push('%');
                uri.push(char::from(HEX[usize::from(byte >> 4)]));
                uri.push(char::from(HEX[usize::from(byte & 0x0f)]));
            }
        }
    }
    uri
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
    let Ok(base) = screenshot_base_dir() else {
        return false;
    };
    let Ok(dir) = ensure_screenshot_dir(&base) else {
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

/// How long a staging temporary has to sit untouched before the housekeeping
/// tick treats it as the leftover of a writer that never finished.
///
/// A publish writes the whole PNG and `sync_all`s it before the rename, so a
/// healthy temporary lives for well under a second even at 4K. The grace is
/// far above that because taking back a temporary a live writer still holds
/// would fail that screenshot outright — the rename would have nothing left
/// to publish. It only has to outlast the write, not the portal's read, so
/// it is the same minute the handed-out files get.
pub(crate) const ORPHANED_TEMP_GRACE: std::time::Duration = std::time::Duration::from_secs(60);

/// Whether `name` is a staging temporary of an atomic write in this
/// directory: hidden, and ending in `.tmp`. See [`write_file_atomically`],
/// which is the only thing that names one.
fn is_screenshot_temp_name(name: &std::ffi::OsStr) -> bool {
    let name = name.to_string_lossy();
    name.starts_with('.') && name.ends_with(".tmp")
}

/// Take back the staging temporaries a writer that died mid-publish left in
/// the screenshot directory, and report how many went.
///
/// [`write_file_atomically`] publishes through a hidden `.tmp` sibling and
/// takes it back on every failure it can see — a failed write, a failed
/// rename. What it cannot see is its own process leaving in between, which
/// is what a killed or crashed compositor does: the pixels are already
/// written, so the leftover is a full-size PNG nothing holds a name for.
/// [`remove_screenshot_file`] only knows the reserved *final* names that
/// were handed out, and a lost temporary never had one, so without this
/// sweep it outlives the session — for ever under the `/tmp` fallback (no
/// `$XDG_RUNTIME_DIR`) until somebody clears the directory by hand.
///
/// The directory is not created here: a session that never took a
/// screenshot should not grow one just to have it swept. A leaf that is
/// missing, or a link or a file planted in place of the real directory, has
/// nothing of ours behind it and is never `read_dir`'d through.
pub(crate) fn remove_orphaned_screenshot_temps() -> usize {
    // An environment this module refuses to write a screenshot into is one
    // it will not sweep either: there is no directory of ours behind it.
    let Ok(base) = screenshot_base_dir() else {
        return 0;
    };
    let dir = screenshot_dir(&base);
    // Vetted exactly as the write path vets it (`ensure_screenshot_dir`):
    // a symlink, a non-directory, or a foreign-owned /
    // group-or-other-reachable leaf planted over the shared temp fallback
    // is refused rather than swept through. Missing is still simply
    // nothing to do — and still not created here.
    match std::fs::symlink_metadata(&dir) {
        Ok(meta) if vet_screenshot_leaf(&dir, &meta).is_ok() => {}
        _ => return 0,
    }
    sweep_orphaned_temps_in(&dir, ORPHANED_TEMP_GRACE)
}

/// [`remove_orphaned_screenshot_temps`] over one directory whose leaf the
/// caller has already vetted.
///
/// Only a regular file directly in the directory, and only once it has sat
/// untouched for `grace`, is taken back. `symlink_metadata` never follows a
/// link, so one planted under a temporary's name is left exactly where it
/// lies and its target keeps its bytes — the discipline
/// [`remove_screenshot_file`] keeps for the final names.
fn sweep_orphaned_temps_in(dir: &Path, grace: std::time::Duration) -> usize {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    let mut removed = 0;
    for entry in entries.flatten() {
        if !is_screenshot_temp_name(&entry.file_name()) {
            continue;
        }
        let path = entry.path();
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if !meta.file_type().is_file() {
            continue;
        }
        // A temporary a writer is still filling is not stale, and its mtime
        // moves with it. An age the filesystem will not report is left alone
        // rather than guessed at.
        let stale = meta
            .modified()
            .ok()
            .and_then(|written| written.elapsed().ok())
            .is_some_and(|age| age >= grace);
        if !stale {
            continue;
        }
        match std::fs::remove_file(&path) {
            Ok(()) => removed += 1,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => tracing::warn!(
                "could not take back the staged screenshot at {}: {e}",
                path.display()
            ),
        }
    }
    if removed > 0 {
        tracing::debug!("swept {removed} orphaned screenshot temporary(s)");
    }
    removed
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Drive one future to completion on this thread.
    ///
    /// The waits under test are woken from the deadline thread, so a waker
    /// that does nothing plus a spin is enough — and the wall-clock guard turns
    /// a deadline that never fires into a failed test rather than a hung suite.
    fn block_on<F: std::future::Future>(future: F) -> F::Output {
        let mut context = std::task::Context::from_waker(std::task::Waker::noop());
        let mut future = std::pin::pin!(future);
        let give_up = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            if let std::task::Poll::Ready(value) = future.as_mut().poll(&mut context) {
                return value;
            }
            assert!(
                std::time::Instant::now() < give_up,
                "the wait never completed"
            );
            std::thread::yield_now();
        }
    }

    /// A reply that is already there is the answer: the deadline exists for a
    /// compositor that never answers, and must not turn a served screenshot
    /// into a failure.
    #[test]
    fn an_answer_that_arrives_is_not_raced_by_the_deadline() {
        let (reply, answers) = async_channel::bounded(1);
        reply
            .try_send(Ok("file:///shot.png".to_owned()))
            .expect("the portal's reply channel takes one answer");

        // Longer than the wait will take, so only the reply can end it.
        let deadline = Deadline::after(std::time::Duration::from_secs(30));
        match block_on(await_answer(&answers, &deadline)) {
            Answer::Replied(Ok(Ok(uri))) => assert_eq!(uri, "file:///shot.png"),
            _ => panic!("the answer the compositor sent is the answer the portal gets"),
        }
    }

    /// No answer ever comes — the capture pass that would have served the
    /// request stalled. The wait has to end by itself, or the application's
    /// portal call stays open for the rest of the session.
    #[test]
    fn a_wait_with_no_answer_ends_at_the_deadline() {
        // The sender stays alive: the channel is open and simply empty, which
        // is the stalled compositor's case rather than a dropped request.
        let (_reply, answers) = async_channel::bounded::<Result<String, String>>(1);
        let deadline = Deadline::after(std::time::Duration::from_millis(20));

        let started = std::time::Instant::now();
        assert!(
            matches!(block_on(await_answer(&answers, &deadline)), Answer::Expired),
            "a wait with nothing coming ends at its deadline"
        );
        assert!(
            started.elapsed() < std::time::Duration::from_secs(5),
            "and ends when the deadline lapses, not when the guard fires"
        );
    }

    /// A request the compositor dropped closes the reply channel. That is a
    /// failed capture and the call ends at once — waiting out the deadline
    /// would only delay an answer that is already known.
    #[test]
    fn a_dropped_request_answers_at_once() {
        let (reply, answers) = async_channel::bounded(1);
        drop(reply);

        // Far longer than the test will take, so a call that waited for it
        // would trip the guard.
        let deadline = Deadline::after(std::time::Duration::from_secs(30));
        assert!(
            matches!(
                block_on(await_answer(&answers, &deadline)),
                Answer::Replied(Err(_))
            ),
            "a closed reply channel is a failed capture"
        );
    }

    /// A queued request is expired exactly at its deadline and not a moment
    /// before: the compositor must not drop a capture that is still inside the
    /// window its own caller is still waiting on.
    #[test]
    fn a_request_expires_at_its_deadline_and_not_before() {
        let (reply, _answers) = async_channel::bounded(1);
        let queued_at = std::time::Instant::now();
        let request = PendingScreenshot {
            output: None,
            window_id: None,
            reply,
            queued_at,
        };

        assert!(!request.has_expired(queued_at), "fresh");
        assert!(
            !request
                .has_expired(queued_at + SCREENSHOT_TIMEOUT - std::time::Duration::from_millis(1)),
            "a millisecond inside the window is still waiting"
        );
        assert!(request.has_expired(queued_at + SCREENSHOT_TIMEOUT));
        assert!(
            request.has_expired(queued_at + SCREENSHOT_TIMEOUT + std::time::Duration::from_secs(1))
        );
    }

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

    /// A capture the compositor could serve answers with the URI.
    #[test]
    fn a_served_capture_answers_with_its_uri() {
        let (code, results) = portal_response(Ok("file:///tmp/shot.png".to_owned()));
        assert_eq!(code, RESPONSE_SUCCESS);
        let uri = results.get("uri").expect("success carries a uri");
        assert_eq!(
            <&str>::try_from(uri).ok(),
            Some("file:///tmp/shot.png"),
            "the answer names the file it wrote"
        );
    }

    /// Every failure the compositor can name — a locked session, the encoder
    /// budget, a failed read-back or write — arrives here as its reason. None
    /// of those is the user cancelling (this method has no picker to cancel
    /// through), so none may be reported as `RESPONSE_CANCELLED`: the
    /// application would show "cancelled" and the reason would be lost.
    #[test]
    fn a_failed_capture_reports_failed_and_not_cancelled() {
        for reason in [
            "the session is locked",
            "the compositor is already encoding 4 screenshots",
            "could not write screenshot file: no space left on device",
            "failed to read the output pixels: the renderer melted",
        ] {
            let (code, results) = portal_response(Err(reason.to_owned()));
            assert_eq!(code, RESPONSE_FAILED, "{reason:?} is a failure");
            assert_ne!(code, RESPONSE_CANCELLED, "{reason:?} is not a cancellation");
            assert!(results.is_empty(), "{reason:?} carries no uri");
        }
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

    /// The portal answers with a URI and the asking application opens exactly
    /// that, so the path is escaped rather than pasted in: a runtime directory
    /// with a space, `#` or `%` in it — or a name that is not UTF-8 at all —
    /// must arrive escaped. Pasted in raw, the space made the URI invalid, `#`
    /// truncated it at a fragment, `%` started an escape the receiver then
    /// mis-decoded, and `display` flattened a non-UTF-8 byte to U+FFFD, which
    /// names a different file. The reply said success for all of them.
    #[test]
    fn a_screenshot_path_is_percent_encoded_into_its_uri() {
        assert_eq!(
            screenshot_uri(Path::new("/run/user/1000/viewport-screenshots/shot.png")),
            "file:///run/user/1000/viewport-screenshots/shot.png",
            "a plain path keeps its slashes and dots and gains a third one"
        );

        // The three that survive `display` intact and still break the
        // receiver's parse: space, the fragment separator, the escape marker.
        assert_eq!(
            screenshot_uri(Path::new("/run/My Dir/viewport-screenshots/a#b%c.png")),
            "file:///run/My%20Dir/viewport-screenshots/a%23b%25c.png"
        );

        #[cfg(unix)]
        {
            use std::ffi::OsStr;
            use std::os::unix::ffi::OsStrExt as _;

            // A byte that is not UTF-8 is encoded as the byte it is, not as
            // the replacement character `display` would have handed over.
            let path = PathBuf::from(OsStr::from_bytes(
                b"/run/user/1000/viewport-screenshots/\xff\xfe.png",
            ));
            assert_eq!(
                screenshot_uri(&path),
                "file:///run/user/1000/viewport-screenshots/%FF%FE.png"
            );
        }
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
            ensure_screenshot_dir(&screenshot_base_dir().expect("a usable runtime directory"))
                .expect("screenshot directory is real");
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

    /// An error the compositor reports reads as a failure on the wire, not as
    /// a cancellation: there is no picker behind this method for the user to
    /// say no to, so the reason must not reach the application disguised as a
    /// refusal. This is `portal_response`'s mapping, pinned so that a change
    /// to either outcome is deliberate rather than accidental — a named reason
    /// carries `RESPONSE_FAILED`, the same as the sibling
    /// `a_failed_capture_reports_failed_and_not_cancelled` pins.
    #[test]
    fn a_capture_the_compositor_could_not_take_is_a_failure() {
        let (interface, channel) = interface(Some(":1.42"));
        let refused = compositor(
            channel,
            Some(Err("could not write screenshot file".to_owned())),
        );

        let (code, results) = call(&interface, Some(":1.42"), HashMap::new());
        refused.join().expect("the compositor side answered");

        assert_eq!(code, RESPONSE_FAILED);
        assert!(results.is_empty());
    }

    /// An existing screenshot directory is only reused when it is the
    /// private one we would have created. A leaf another user planted —
    /// what a shared base directory such as `/tmp` allows — or one that
    /// any group or other can reach is refused instead of adopted, so the
    /// screenshot never lands in a directory somebody else controls.
    #[cfg(unix)]
    #[test]
    fn an_existing_screenshot_directory_must_be_private() {
        use std::os::unix::fs::PermissionsExt as _;

        let scratch = ScratchDir::new("insecure");
        let base = scratch.path().join("base");
        std::fs::create_dir_all(&base).expect("base dir");
        let dir = base.join("viewport-screenshots");
        std::fs::create_dir_all(&dir).expect("leaf dir");

        // 0777 is what a shared directory looks like: anyone may pre-plant
        // a name in the directory we are about to write screenshots into.
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o777))
            .expect("world-writable leaf");
        let err = ensure_screenshot_dir(&base)
            .expect_err("a world-writable screenshot directory is refused");
        assert!(err.contains("0777"), "refusal names the mode: {err}");

        // 0755 still lets everyone list the screenshots taken: not the
        // 0700 directory we would have made.
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755))
            .expect("walkable leaf");
        assert!(
            ensure_screenshot_dir(&base).is_err(),
            "a group/other-accessible screenshot directory is refused"
        );

        // The directory we would have created ourselves is reused as it is.
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))
            .expect("private leaf");
        assert_eq!(
            ensure_screenshot_dir(&base).expect("a private directory is reused"),
            dir
        );
    }

    /// The ownership half of the same rule: a directory another user planted
    /// is refused even when its mode looks right — they can still rename,
    /// symlink and read inside a directory they own. The verdict is a pure
    /// decision over `(uid, mode)` so this runs without a second user.
    #[cfg(unix)]
    #[test]
    fn a_screenshot_directory_owned_by_another_user_is_refused() {
        let euid = unsafe { libc::geteuid() };
        let other = if euid == 0 { 1000 } else { 0 };

        assert_eq!(
            existing_dir_violation(euid, 0o700),
            None,
            "our own 0700 directory is the one we would have made"
        );
        let err = existing_dir_violation(other, 0o700)
            .expect("a directory owned by another uid is refused");
        assert!(
            err.contains(&format!("uid {other}")) && err.contains(&format!("uid {euid}")),
            "refusal names both owners: {err}"
        );
        // Ownership is reported before the mode, so a foreign 0777 directory
        // says who owns it rather than only that its mode is wrong.
        assert!(
            existing_dir_violation(other, 0o777)
                .expect("a foreign world-writable directory is refused")
                .contains("owned by"),
            "the owner is the first thing named"
        );
    }

    /// An empty or relative `XDG_RUNTIME_DIR` is refused instead of being
    /// joined onto: as `""` it makes the screenshot directory a relative
    /// path under the compositor's working directory, and a relative value
    /// does the same — neither is the private runtime directory the
    /// confinement assumes.
    #[test]
    fn a_relative_or_empty_runtime_dir_is_refused() {
        use std::ffi::OsStr;

        let temp = Path::new("/tmp");

        let err = base_dir_from(Some(OsStr::new("")), temp).expect_err("empty is refused");
        assert!(
            err.contains("XDG_RUNTIME_DIR") && err.contains("empty"),
            "refusal names the empty variable: {err}"
        );

        for relative in ["run/user/1000", "viewport-screenshots", "./shots", "."] {
            let err = base_dir_from(Some(OsStr::new(relative)), temp)
                .expect_err("a relative value is refused");
            assert!(
                err.contains(relative) && err.contains("not an absolute path"),
                "{relative:?} is refused as relative: {err}"
            );
        }

        // An absolute runtime directory is used as it stands; unset still
        // falls back to the temp directory, which the spec allows.
        assert_eq!(
            base_dir_from(Some(OsStr::new("/run/user/1000")), temp).expect("absolute is usable"),
            PathBuf::from("/run/user/1000")
        );
        assert_eq!(
            base_dir_from(None, temp).expect("unset falls back"),
            temp.to_path_buf()
        );

        // The fallback is held to the same rule: a relative temp directory
        // would put the screenshots under the working directory too.
        assert!(
            base_dir_from(None, Path::new("tmp")).is_err(),
            "a relative temp directory is refused"
        );
    }

    /// A staging temporary whose writer died is swept once it is stale, and
    /// nothing else in the directory is: a temporary a live writer still
    /// holds, a published screenshot, a name that is not one of these
    /// temporaries, and a link planted under a temporary's name.
    #[cfg(unix)]
    #[test]
    fn a_stale_staged_temporary_is_swept_and_a_live_one_is_kept() {
        use std::os::unix::fs::symlink;

        let scratch = ScratchDir::new("sweep");
        let dir = scratch.path().join("shots");
        std::fs::create_dir_all(&dir).expect("shots dir");

        // Named exactly as `write_file_atomically` names one.
        let stale = dir.join(".viewport-screenshot-1-2.3.0-0.tmp");
        // Not one of these temporaries: visible, so not hidden, and hidden
        // but not `.tmp`. Neither is the sweep's to take.
        let visible = dir.join("shot.png.tmp");
        let hidden_other = dir.join(".viewport-screenshot-1-2.png");
        for path in [&stale, &visible, &hidden_other] {
            std::fs::write(path, b"\x89PNG staged").expect("staged file");
        }
        // A link under a temporary's name points out of the directory: the
        // sweep must neither follow it nor take the entry.
        let victim = scratch.path().join("victim.png");
        std::fs::write(&victim, b"victim").expect("victim file");
        let linked = dir.join(".viewport-screenshot-1-2.3.2-0.tmp");
        symlink(&victim, &linked).expect("planted link");

        // A zero grace makes the one temporary there is stale: exactly it
        // goes, and nothing that is not one of these temporaries does.
        assert_eq!(
            sweep_orphaned_temps_in(&dir, std::time::Duration::ZERO),
            1,
            "exactly the orphaned temporary went"
        );
        assert!(!stale.exists(), "the orphaned temporary is gone");
        for path in [&visible, &hidden_other, &linked] {
            assert!(
                std::fs::symlink_metadata(path).is_ok(),
                "{} was left alone",
                path.display()
            );
        }
        assert_eq!(
            std::fs::read(&victim).expect("victim intact"),
            b"victim".to_vec(),
            "the link was not followed"
        );

        // A temporary younger than the grace may be a write in progress, so
        // the real grace keeps it.
        let live = dir.join(".viewport-screenshot-1-2.3.1-0.tmp");
        std::fs::write(&live, b"\x89PNG staged").expect("staged file");
        assert_eq!(
            sweep_orphaned_temps_in(&dir, ORPHANED_TEMP_GRACE),
            0,
            "a fresh temporary is not old enough to be an orphan"
        );
        assert!(live.exists(), "the live temporary survived the tick");
    }
}
