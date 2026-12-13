// SPDX-License-Identifier: MIT
//
// The shell, out of process, rendered by Chromium.
//
// The third engine, and the first that this compositor does not link. Chromium
// is started as a child process and driven over the DevTools protocol, which
// buys two things that matter more than they sound:
//
// * There is no engine dependency. This crate compiles in seconds against
//   serde_json and a pipe, on a machine with no browser installed, and the
//   engine comes from whatever `chromium` is on PATH.
//
// * The bridge needs no engine API. `Runtime.addBinding` puts a function in
//   the page that calls back out to us, and `Runtime.evaluate` puts a message
//   in — which is exactly the shape of `window.webkit.messageHandlers` and
//   `CustomEvent` that `data/shell/*.js` already speaks, once
//   `viewport_ipc::js::BRIDGE_SHIM` has hung the familiar name on it.
//
// Everything else is the WebKitGTK backend's: the window is an ordinary
// Wayland client of this compositor, on the connection the compositor made and
// handed over, so it is drawn under every window, receives every click that
// misses one, and is paced by `wl_surface::frame`. See
// `crates/viewport/src/shell_client.rs`.
//
// What this is *not* is CEF. CEF embeds the same engine as a library, with
// offscreen rendering that hands over a DMA-BUF directly — a better fit for
// the in-process backend and a much larger piece of work; see
// `crates/viewport/src/shell_backend.rs` for what it would take. This is the
// same Blink either way, which is what makes it worth having now.
//
// The transport is `--remote-debugging-pipe` rather than a port. A debugging
// *port* is a socket on the machine that anything local can connect to, and
// what it can do there is drive the desktop; the pipe is two file descriptors
// that only this process holds.
//
// A pipe that ends is not the end of this process. The browser is started
// again behind a bounded, doubling wait, the page target is announced again,
// and the compositor events that arrived while there was no page are replayed
// into the new document when it loads — see `Shell::lost`. What that cannot do
// is take over the compositor connection this process was given. That
// connection is a socketpair created for one shell process and inserted as the
// shell's client at that moment (the compositor's `shell_client`), and this
// process keeps its end open for as long as it lives — so a second browser
// speaking on it would re-announce object ids the compositor still holds, and
// the compositor would answer the collision with a protocol error. A browser
// that cannot be brought back from here is therefore handed to the compositor,
// which starts a new process on a new connection. That handover is an exit,
// and it says what it was for.

use std::io::{Read, Write};
use std::os::fd::{AsRawFd as _, OwnedFd};
use std::path::Path;
use std::process::{Child, Command};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

use anyhow::{anyhow, Context as _, Result};
use serde_json::Value;

use viewport_shell_bridge::cdp::{is_reply, CdpSession, CdpSink};
use viewport_shell_bridge::{
    extra_args_env, init_tracing, DocumentGuard, Line, Options, PrivateDir, Sender,
    DEFAULT_QUEUE_LIMIT,
};

/// How many times the browser is started again in this process before the
/// shell says it cannot be brought back from here.
///
/// The same order as the compositor's own restart budget (`shell_client`'s
/// `RESTART_LIMIT`), for the same reason: a browser that has died four times
/// with a doubling wait between the tries is not something another try fixes.
const RECONNECT_LIMIT: u32 = 4;

/// The first wait before starting the browser again, doubled for each attempt
/// after it: 250ms, 500ms, 1s, 2s.
///
/// Short, because unlike a restart from the compositor this path keeps the
/// queued events in memory — every millisecond of it is a millisecond the
/// desktop has no page, and a browser start is the only thing being waited
/// for. What the wait is *for* is the fault that needs a moment: a browser
/// that died of the GPU or of memory pressure, where asking again immediately
/// asks the same resource again.
const RECONNECT_BACKOFF: Duration = Duration::from_millis(250);

/// The longest a restart is ever put off.
const RECONNECT_CAP: Duration = Duration::from_secs(8);

/// How long a browser that has come back has to show a page.
///
/// A browser that starts and then neither attaches nor exits is the one shape
/// of failure no event will report: nothing is reading the pipe, so there is no
/// loss, and the desktop would stay blank forever with events piling into the
/// queue. Fifteen seconds is several times a cold page load on this compositor,
/// which is the slowest thing being waited for.
const RECONNECT_SETTLE: Duration = Duration::from_secs(15);

/// How long recovery has after the session reports its attach exhausted.
///
/// The browser is still there — it refused every `Target.attachToTarget`, or
/// its reply cost the bridge its install — and the announcements that would
/// restart the attempt may never come, so the session cannot wait for
/// another. The same settle window as a restarted browser gets: long enough
/// for a page announcement that is genuinely on its way, bounded enough that
/// the queue's silent shedding ends with an exit the compositor can answer
/// with a fresh shell process on a connection of its own.
const ATTACH_SETTLE: Duration = Duration::from_secs(15);

/// Where the browser is.
fn chromium_binary() -> String {
    std::env::var("VIEWPORT_CHROMIUM_BIN").unwrap_or_else(|_| "chromium".to_owned())
}

fn main() -> Result<()> {
    init_tracing();

    let args: Vec<String> = std::env::args().collect();
    let options = Options::parse_checked(&args)?;

    // A profile directory of its own, thrown away with the process. Chromium
    // refuses to share one between instances, and a shell that inherited the
    // user's browsing profile would be a desktop with their cookies in it.
    // The RAII handle removes the directory on drop even if `Browser::start`
    // fails.
    let profile = PrivateDir::new("viewport-shell")?;

    let browser = Browser::start(&options, profile.path())?;

    // Whatever happened, do not leave a browser running against a compositor
    // that is no longer listening to it. The shell's state stops it when it
    // drops — after the last restart attempt, and before `profile` deletes the
    // user-data directory underneath it.
    run(browser, &options, profile.path())
}

/// Why the browser's half of the DevTools pipe ended.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Lost {
    /// The browser closed its end. In practice it is exiting.
    Closed,
    /// Reading it failed.
    Read(String),
}

impl std::fmt::Display for Lost {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Closed => f.write_str("the browser closed the pipe"),
            Self::Read(e) => write!(f, "reading the pipe failed: {e}"),
        }
    }
}

/// What the main loop is woken by.
enum Incoming {
    /// A DevTools message from the browser.
    Cdp(Value),
    /// A line from the compositor, or its socket closing.
    Compositor(Line),
    /// The browser's half of the DevTools pipe ended.
    Lost(Lost),
}

/// Hand one compositor line to the main loop, without letting a flood grow
/// the channel.
///
/// The socket reader cannot block: the compositor drops a shell that stops
/// reading its socket. A full queue therefore drops an event, which is the
/// same choice the pre-attach queue below makes. `Line::Closed` is not one of
/// a run of events — it is the session ending — so it waits for a slot
/// instead of being the message a full queue swallows.
fn forward_compositor(tx: &mpsc::SyncSender<Incoming>, line: Line) -> bool {
    match line {
        Line::Closed => tx.send(Incoming::Compositor(Line::Closed)).is_ok(),
        event => tx.try_send(Incoming::Compositor(event)).is_ok(),
    }
}

impl CdpSink for Browser {
    fn send(&mut self, message: &Value) -> Result<()> {
        Browser::send(self, message)
    }
}

fn run(mut browser: Browser, options: &Options, profile: &Path) -> Result<()> {
    // Bounded like the GTK and servo backends' inbound queues. The two
    // readers — the compositor socket and the DevTools pipe — are both
    // producers, and the main loop can block writing a command to a browser
    // that is not reading, so an unbounded channel here grew with a flood
    // until the shell was killed for it.
    let (tx, rx) = mpsc::sync_channel::<Incoming>(DEFAULT_QUEUE_LIMIT);
    let guard_stale = Arc::new(AtomicBool::new(false));
    let devtools_drop_warned = Arc::new(AtomicBool::new(false));
    let reply_lost = Arc::new(AtomicBool::new(false));

    browser.read_into(
        tx.clone(),
        Arc::clone(&guard_stale),
        Arc::clone(&devtools_drop_warned),
        Arc::clone(&reply_lost),
    )?;
    let out = {
        let tx = tx.clone();
        viewport_shell_bridge::connect(&options.socket, move |line| {
            if !forward_compositor(&tx, line) {
                tracing::warn!("the shell's incoming queue is full; dropping a message");
            }
        })?
    };

    Shell {
        browser,
        options,
        profile,
        session: CdpSession::new(),
        out,
        backoff: Backoff::default(),
        restart_pending: false,
        restart_deadline: None,
        stale: guard_stale,
        drop_warned: devtools_drop_warned,
        reply_lost,
        tx,
        rx,
    }
    .run()
}

/// Whether the shell's main loop has anything left to do.
enum Step {
    Continue,
    Stop,
}

/// Whether a wait ended because it was over, or because the session was.
enum Wait {
    Due,
    Stop,
}

/// The shell's state, and the loop that drives it.
///
/// Owns the browser, because a restart replaces the process and every way out
/// of here has to leave no browser behind — including the `?`. `Drop` is what
/// makes that hold for all of them.
struct Shell<'a> {
    browser: Browser,
    options: &'a Options,
    profile: &'a Path,
    session: CdpSession,
    out: Sender,
    backoff: Backoff,
    /// Set when the browser running is one this process started after a loss,
    /// and it has not shown a page yet. A second loss with this set is a
    /// browser that cannot take this process's compositor connection over; see
    /// `lost`.
    restart_pending: bool,
    /// When a browser this process [started has to have shown a page by][deadline], if one
    /// is on its way. A browser that neither attaches nor exits reports
    /// nothing at all, so the main loop waits on this instead of on the
    /// channel alone; see [`RECONNECT_SETTLE`].
    ///
    /// Two things arm it: the restart path, when this process brought a
    /// browser back after a pipe loss, and `attach_exhausted` on the
    /// session — the browser refused every attach, or its reply cost the
    /// bridge its install, and the announcements that restart the count
    /// may never come. The first startup arm covers the same shape
    /// before any loss: a browser that starts and neither attaches nor
    /// exits reports nothing, and at startup there is no `Lost` to arm
    /// the deadline on.
    ///
    /// [deadline]: Shell::has_to_show_a_page_by
    restart_deadline: Option<Instant>,
    /// Set by the reader when frame bookkeeping was dropped under load.
    stale: Arc<AtomicBool>,
    /// Set by the reader the first time a DevTools message was dropped.
    drop_warned: Arc<AtomicBool>,
    /// Set by the reader when a DevTools *reply* was dropped under load.
    ///
    /// An event the queue could not take will come again; a reply will not,
    /// and one of them installs the bridge. The session decides which reply it
    /// is still waiting on.
    reply_lost: Arc<AtomicBool>,
    tx: mpsc::SyncSender<Incoming>,
    rx: mpsc::Receiver<Incoming>,
}

impl Drop for Shell<'_> {
    fn drop(&mut self) {
        self.browser.stop();
    }
}

impl Shell<'_> {
    /// The main loop: one event in, one step forward.
    fn run(mut self) -> Result<()> {
        // The page target is discovered rather than assumed: the browser is
        // asked to announce its targets, and the attach that follows is what
        // installs the bridge.
        self.session.start(&mut self.browser)?;
        // The first browser is a browser this process started too, and it is
        // owed the same settle window as a restarted one: one that starts and
        // neither attaches nor exits reports nothing at all, and at startup
        // there is no pipe loss to arm the deadline on. Fifteen seconds is
        // several times a cold page load (see `RECONNECT_SETTLE`).
        self.restart_deadline = Some(Instant::now() + RECONNECT_SETTLE);

        loop {
            let event = match self.restart_deadline {
                // A restart is in flight: wait for the channel, but not
                // forever. Nothing reports a browser that is up and silent.
                Some(deadline) => {
                    let left = deadline.saturating_duration_since(Instant::now());
                    match self.rx.recv_timeout(left) {
                        Ok(event) => event,
                        Err(mpsc::RecvTimeoutError::Timeout) => {
                            let dropped = self.session.queued_dropped();
                            let shed = if dropped > 0 {
                                format!(", after shedding {dropped} queued compositor event(s)")
                            } else {
                                String::new()
                            };
                            return Err(anyhow!(
                                "the browser this process started has not shown a page within \
                                 {:?}{shed} {} and has not exited; the compositor starts a \
                                 new shell process",
                                self.has_to_show_a_page_by(deadline),
                                if self.session.attach_exhausted() {
                                    "— the browser exhausted its attach attempts"
                                } else {
                                    ""
                                },
                            ));
                        }
                        Err(mpsc::RecvTimeoutError::Disconnected) => return Ok(()),
                    }
                }
                None => match self.rx.recv() {
                    Ok(event) => event,
                    Err(_) => return Ok(()),
                },
            };
            if self.stale.swap(false, Ordering::AcqRel) {
                self.session.handle_stale_guard(&mut self.browser)?;
            }
            if self.reply_lost.swap(false, Ordering::AcqRel) {
                self.session.handle_dropped_reply(&mut self.browser)?;
            }
            match event {
                Incoming::Lost(cause) => {
                    if let Step::Stop = self.lost(cause)? {
                        return Ok(());
                    }
                }
                Incoming::Compositor(Line::Closed) => {
                    tracing::info!("the compositor closed the socket; stopping");
                    return Ok(());
                }
                Incoming::Compositor(Line::Event(json)) => {
                    self.session
                        .handle_compositor_event(&mut self.browser, json)?;
                }
                Incoming::Cdp(message) => {
                    self.session
                        .handle_cdp(&mut self.browser, &self.out, message)?;
                }
            }
            if self.session.is_ready() {
                // A page that is up and being evaluated into ends the run of
                // losses: the next one starts its waits over, whatever restart
                // produced this page has arrived, and its deadline is done.
                self.backoff.reset();
                self.restart_pending = false;
                self.restart_deadline = None;
            } else if self.session.attach_exhausted()
                && self
                    .restart_deadline
                    .is_none_or(|deadline| deadline <= Instant::now())
            {
                // The browser refused every attach, or its reply cost the
                // bridge its install, and nothing will ask again on its
                // own: the announcements that restart the count may never
                // come, so this is the last signal there will be. Arm the
                // recovery deadline — a page announcement genuinely on its
                // way still has its window, and when it lapses the exit
                // below hands the shell to the compositor for a fresh
                // process, instead of waiting for ever while the queue
                // sheds. A deadline already armed (the restart window, the
                // startup window) is kept, not extended past itself.
                self.restart_deadline = Some(Instant::now() + ATTACH_SETTLE);
            }
        }
    }

    /// The wait a deadline was armed with, for the exit that names it.
    ///
    /// `Instant` carries no memory of the `Duration` it was set with, and
    /// the exit line has always named that duration. The two arming
    /// windows are the same fifteen seconds by design
    /// ([`RECONNECT_SETTLE`] and [`ATTACH_SETTLE`] are the same value),
    /// so an attach exhaustion reads within it rather than inventing one.
    fn has_to_show_a_page_by(&self, deadline: Instant) -> Duration {
        let _ = deadline;
        if self.session.attach_exhausted() {
            ATTACH_SETTLE
        } else {
            RECONNECT_SETTLE
        }
    }

    /// The DevTools pipe ended: bring the browser back, or say why not.
    ///
    /// The session is forgotten before anything else, and the queue it holds
    /// is not: events that arrive from the compositor between here and the new
    /// page's load are what the drop would otherwise lose, and they wait in
    /// the same place events wait during startup.
    fn lost(&mut self, cause: Lost) -> Result<Step> {
        let page_was_ready = self.session.is_ready();
        tracing::error!("the browser's devtools pipe ended ({cause})");
        self.session.handle_disconnect();
        // The old browser is reaped before a new one is started: its command
        // pipe is the shutdown request, and leaving it open would leave a
        // process holding the profile directory the next one needs.
        self.browser.stop();

        if self.restart_pending && !page_was_ready {
            // The browser this process started last time never got as far as
            // a page, which is what a browser on a spent compositor connection
            // looks like from in here. Another one from this process would do
            // the same thing; the compositor can start a shell on a connection
            // of its own. Not exit 88: that means "leave this page down", and
            // this is the opposite of a page that is out of tries.
            return Err(anyhow!(
                "the browser this process started exited before it could attach, so it \
                 cannot take over the compositor connection this shell was given; \
                 the compositor starts a new shell process. Last cause: {cause}"
            ));
        }
        self.restart(cause)
    }

    /// Start the browser again, after the wait, without losing the queue.
    fn restart(&mut self, cause: Lost) -> Result<Step> {
        loop {
            let Some(delay) = self.backoff.next() else {
                tracing::error!(
                    "the browser could not be started again in {} tries; the compositor \
                     starts a new shell process",
                    self.backoff.attempts()
                );
                return Err(anyhow!(
                    "the browser could not be brought back after {} tries \
                     (last cause: {cause}); the compositor starts a new shell process",
                    self.backoff.attempts()
                ));
            };
            if let Wait::Stop = self.wait(delay)? {
                return Ok(Step::Stop);
            }
            match Browser::start(self.options, self.profile) {
                Ok(browser) => {
                    self.browser = browser;
                    if let Err(e) = self.start_over() {
                        tracing::warn!("the browser came back but would not take commands: {e:#}");
                        self.browser.stop();
                        continue;
                    }
                    tracing::warn!(
                        "the browser is back after {delay:?}; the page is attached again and \
                         the events queued while it was gone are replayed on load"
                    );
                    self.restart_pending = true;
                    self.restart_deadline = Some(Instant::now() + RECONNECT_SETTLE);
                    return Ok(Step::Continue);
                }
                Err(e) => tracing::warn!("could not start the browser again: {e:#}"),
            }
        }
    }

    /// Wire a browser this process just started to the loop.
    ///
    /// Its reader on a thread of its own, and the page target enabled from
    /// scratch: `setDiscoverTargets` is what makes a browser announce a page
    /// that already exists, which is the whole of "attach to it again".
    fn start_over(&mut self) -> Result<()> {
        self.browser.read_into(
            self.tx.clone(),
            Arc::clone(&self.stale),
            Arc::clone(&self.drop_warned),
            Arc::clone(&self.reply_lost),
        )?;
        self.session.start(&mut self.browser)
    }

    /// Wait out the backoff while still taking what the compositor says.
    ///
    /// These are the events the whole path exists to keep, so they are queued
    /// in the session — which has no page to evaluate into until it attaches
    /// again — rather than dropped. `Line::Closed` is the session ending, and
    /// ends the wait.
    fn wait(&mut self, delay: Duration) -> Result<Wait> {
        let deadline = Instant::now() + delay;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            match self.rx.recv_timeout(left) {
                Ok(event) => match event {
                    Incoming::Compositor(Line::Event(json)) => {
                        self.session
                            .handle_compositor_event(&mut self.browser, json)?;
                    }
                    Incoming::Compositor(Line::Closed) => {
                        tracing::info!("the compositor closed the socket; stopping");
                        return Ok(Wait::Stop);
                    }
                    // Nothing is reading the pipe any more, and anything that
                    // arrived before the loss belongs to the session that is
                    // gone. The reader's own report was the loss.
                    Incoming::Cdp(_) | Incoming::Lost(_) => {}
                },
                Err(mpsc::RecvTimeoutError::Timeout) => return Ok(Wait::Due),
                Err(mpsc::RecvTimeoutError::Disconnected) => return Ok(Wait::Stop),
            }
            if Instant::now() >= deadline {
                return Ok(Wait::Due);
            }
        }
    }
}

/// Bounded exponential backoff for starting the browser again.
///
/// The compositor keeps one of these for whole shell processes and it never
/// gives up, on purpose. This one is the inner loop of the same fault and does
/// give up: a browser that cannot be started four times over, with a doubling
/// wait between the tries, is a fault for the outer loop to answer — with a
/// new process on a new compositor connection — rather than something to keep
/// retrying from a shell whose connection is already spoken for.
#[derive(Debug, Default)]
struct Backoff {
    attempts: u32,
}

impl Backoff {
    /// The wait before the next attempt, or `None` when the budget is spent.
    fn next(&mut self) -> Option<Duration> {
        if self.attempts >= RECONNECT_LIMIT {
            return None;
        }
        let wait = delay_for(self.attempts);
        self.attempts = self.attempts.saturating_add(1);
        Some(wait)
    }

    /// A page that came back ends the run: the next loss starts over.
    fn reset(&mut self) {
        self.attempts = 0;
    }

    fn attempts(&self) -> u32 {
        self.attempts
    }
}

/// The wait before attempt `attempt`, counted from zero:
/// [`RECONNECT_BACKOFF`] doubled per attempt and held at [`RECONNECT_CAP`].
fn delay_for(attempt: u32) -> Duration {
    RECONNECT_BACKOFF
        .saturating_mul(1 << attempt.min(16))
        .min(RECONNECT_CAP)
}

/// Read the browser's half of the protocol on a thread of its own.
///
/// A pipe and a sender are the whole of its input, which is what makes it
/// testable without a browser: a test writes a message into a pipe and closes
/// it, and gets a message and a [`Lost`] back.
fn read_devtools(
    read: OwnedFd,
    tx: mpsc::SyncSender<Incoming>,
    guard_stale: Arc<AtomicBool>,
    drop_warned: Arc<AtomicBool>,
    reply_lost: Arc<AtomicBool>,
) {
    const MAX_CDP_MESSAGE: usize = 64 << 20;
    let mut file = std::fs::File::from(read);
    let mut pending = Vec::new();
    let mut discarding = false;
    let mut buffer = [0u8; 16 * 1024];
    let lost = loop {
        let read = match file.read(&mut buffer) {
            Ok(0) => break Lost::Closed,
            Ok(n) => n,
            Err(e) => {
                tracing::error!("reading from the browser: {e}");
                break Lost::Read(e.to_string());
            }
        };
        let mut slice = &buffer[..read];
        if discarding {
            if let Some(end) = slice.iter().position(|byte| *byte == 0) {
                discarding = false;
                slice = &slice[end + 1..];
            } else {
                continue;
            }
        }
        if pending.len().saturating_add(slice.len()) > MAX_CDP_MESSAGE {
            pending.clear();
            if !guard_stale.swap(true, Ordering::AcqRel) {
                tracing::warn!(
                    "devtools message exceeded {MAX_CDP_MESSAGE} bytes; \
                     discarding until next NUL and waiting for a fresh frame tree"
                );
            }
            if let Some(end) = slice.iter().position(|byte| *byte == 0) {
                slice = &slice[end + 1..];
            } else {
                discarding = true;
                continue;
            }
        }
        pending.extend_from_slice(slice);
        // Messages are NUL-terminated rather than newline delimited: the
        // protocol carries JSON that may contain a newline inside a string,
        // and does not escape it.
        while let Some(end) = pending.iter().position(|byte| *byte == 0) {
            let message: Vec<u8> = pending.drain(..=end).collect();
            let message = &message[..message.len() - 1];
            match serde_json::from_slice::<Value>(message) {
                Ok(value) => match tx.try_send(Incoming::Cdp(value)) {
                    Ok(()) => {}
                    // The main loop is behind. Dropping here is what keeps
                    // this thread draining the browser's pipe, which is what
                    // lets a browser that is blocked writing finish and read
                    // commands again. Frame bookkeeping is the part that must
                    // not vanish unnoticed.
                    Err(mpsc::TrySendError::Full(message)) => {
                        let Incoming::Cdp(value) = message else {
                            // Only `Cdp` is sent here; another variant in a
                            // full queue cannot happen and has no policy to
                            // run.
                            return;
                        };
                        if DocumentGuard::is_guard_critical(&value) {
                            if !guard_stale.swap(true, Ordering::AcqRel) {
                                tracing::warn!(
                                    "the shell's incoming queue is full; a frame update was \
                                     dropped, waiting for a frame tree"
                                );
                            }
                        } else {
                            // A reply answers something that was asked for, and
                            // nothing will ask again on its own: the session
                            // decides whether it is still waiting on one. A
                            // lost attach reply is the shell with no page.
                            if is_reply(&value) {
                                reply_lost.store(true, Ordering::Release);
                            }
                            if !drop_warned.swap(true, Ordering::Relaxed) {
                                tracing::warn!(
                                    "the shell's incoming queue is full; dropping a devtools message"
                                );
                            }
                        }
                    }
                    // The main loop has stopped; nothing is left to deliver
                    // to.
                    Err(mpsc::TrySendError::Disconnected(_)) => return,
                },
                Err(e) => tracing::warn!("undecodable devtools message: {e}"),
            }
        }
    };
    // The browser is gone. The main loop must hear it even if the queue is
    // full, so this one waits for a slot.
    let _ = tx.send(Incoming::Lost(lost));
}

/// The browser process, and the pipe the protocol travels over.
struct Browser {
    child: Child,
    /// Commands out. The read half is the browser's fd 3. `None` once the pipe
    /// has been dropped, which is how a restart begins: the old browser's
    /// halves are closed before a new one is started, or the old one never
    /// sees the EOF that asks it to go.
    write: Option<std::fs::File>,
    /// Replies and events in. The write half is the browser's fd 4.
    read: Option<OwnedFd>,
}

impl Browser {
    fn start(options: &Options, profile: &std::path::Path) -> Result<Self> {
        use rustix::pipe::pipe;

        // Two pipes, because the protocol is full duplex and a pipe is not.
        let (to_browser_read, to_browser_write) = pipe().context("making the command pipe")?;
        let (from_browser_read, from_browser_write) = pipe().context("making the event pipe")?;

        let binary = chromium_binary();
        let mut command = Command::new(&binary);
        command
            .arg("--ozone-platform=wayland")
            // No tabs, no toolbar, no omnibox: the page is the whole window.
            .arg(format!("--app={}", options.url))
            .arg(format!("--user-data-dir={}", profile.display()))
            .arg("--no-first-run")
            .arg("--no-default-browser-check")
            .arg("--disable-search-engine-choice-screen")
            // Or the first run blocks on a keyring that a session with no
            // desktop yet has nothing to unlock it with.
            .arg("--password-store=basic")
            // fds 3 and 4 rather than a port; see the note at the top.
            .arg("--remote-debugging-pipe");

        // The GPU in the browser process rather than one of its own.
        //
        // Not a preference: with a separate GPU process, Chromium's segfaults
        // on this compositor — `GPU process exited unexpectedly: exit_code=139`
        // three times over — and it falls back to software rendering, which
        // means shared-memory buffers, which the shell element cannot draw at
        // all. In-process it produces a DMA-BUF on the first frame.
        //
        // Set `VIEWPORT_CHROMIUM_GPU_PROCESS=1` to get the separate process
        // back, which is worth trying on a machine where this is not true —
        // and worth knowing about when comparing this backend's numbers
        // against one whose engine runs its GPU work elsewhere.
        if std::env::var_os("VIEWPORT_CHROMIUM_GPU_PROCESS").is_none() {
            command.arg("--in-process-gpu");
        }
        if options.inspector {
            command.arg("--auto-open-devtools-for-tabs");
        }
        for extra in extra_args_env("VIEWPORT_CHROMIUM_ARGS") {
            command.arg(extra);
        }

        let child_read = to_browser_read.as_raw_fd();
        let child_write = from_browser_write.as_raw_fd();
        // SAFETY: `dup2` is async-signal-safe, which is the whole requirement
        // on a `pre_exec` closure. Nothing here allocates or takes a lock.
        //
        // The compositor's own Wayland socket is *not* touched: it arrives on
        // this process as `WAYLAND_SOCKET` with close-on-exec already cleared,
        // and is inherited by the browser untouched — which is what makes the
        // browser the shell rather than an ordinary client.
        unsafe {
            use std::os::unix::process::CommandExt as _;
            command.pre_exec(move || {
                use std::os::fd::{BorrowedFd, FromRawFd as _};
                let read = BorrowedFd::borrow_raw(child_read);
                let write = BorrowedFd::borrow_raw(child_write);
                // Owned only so that `dup2` will take them as a destination.
                // Forgotten rather than dropped: dropping closes the very
                // descriptors this just set up, and the exec is next.
                let mut three = OwnedFd::from_raw_fd(3);
                let mut four = OwnedFd::from_raw_fd(4);
                let result = rustix::io::dup2(read, &mut three)
                    .and_then(|()| rustix::io::dup2(write, &mut four));
                std::mem::forget(three);
                std::mem::forget(four);
                result.map_err(std::io::Error::from)?;
                Ok(())
            });
        }

        let child = command
            .spawn()
            .with_context(|| format!("starting {binary}"))?;
        tracing::info!("started {binary} as pid {} on {}", child.id(), options.url);

        // The child's ends belong to the child now. Holding them open here
        // would mean never seeing the browser's side of the pipe close.
        drop(to_browser_read);
        drop(from_browser_write);

        Ok(Self {
            child,
            write: Some(std::fs::File::from(to_browser_write)),
            read: Some(from_browser_read),
        })
    }

    /// Read the browser's half of the protocol on a thread of its own.
    fn read_into(
        &mut self,
        tx: mpsc::SyncSender<Incoming>,
        guard_stale: Arc<AtomicBool>,
        drop_warned: Arc<AtomicBool>,
        reply_lost: Arc<AtomicBool>,
    ) -> Result<()> {
        let read = self
            .read
            .take()
            .ok_or_else(|| anyhow!("the event pipe is already being read"))?;
        std::thread::Builder::new()
            .name("devtools".into())
            .spawn(move || read_devtools(read, tx, guard_stale, drop_warned, reply_lost))
            .context("starting the devtools reader")?;
        Ok(())
    }

    fn send(&mut self, message: &Value) -> Result<()> {
        let Some(write) = self.write.as_mut() else {
            return Err(anyhow!("the devtools pipe is closed"));
        };
        let mut bytes = serde_json::to_vec(message).context("encoding a devtools command")?;
        bytes.push(0);
        // One owned File for the browser's life: every command writes through
        // it directly, so no fd is duplicated per command. Dropping it in
        // `stop()` closes the pipe — the EOF that asks the browser to exit.
        write
            .write_all(&bytes)
            .context("writing a devtools command")?;
        Ok(())
    }

    /// Ask the browser to go, then make sure it did.
    ///
    /// Closing the command pipe is how a browser started this way is asked to
    /// exit: it sees EOF on fd 3 and shuts down on its own, which is the
    /// graceful path. Killing it is what happens if it will not.
    ///
    /// `&mut self` rather than `self` because a restart runs this on the
    /// browser being replaced, and because the shell's own drop runs it on
    /// whatever is left: both halves are taken, so a second call has nothing
    /// left to close and only reaps what is already gone.
    fn stop(&mut self) {
        // Both halves: the write end is the request, and the read end is held
        // here only when the reader thread never started.
        drop(self.write.take());
        drop(self.read.take());

        // Three seconds of patience, checked in hundred-millisecond steps,
        // before reaching for the kill switch. `try_wait` reaps on sight.
        for _ in 0..30 {
            match self.child.try_wait() {
                Ok(Some(_)) => return,
                Ok(None) => std::thread::sleep(Duration::from_millis(100)),
                Err(_) => break,
            }
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A producer faster than the consumer must not grow the channel, but the
    /// session ending is not one of the messages that may be dropped.
    #[test]
    fn a_full_inbound_queue_drops_events_but_not_the_close() {
        let (tx, rx) = mpsc::sync_channel::<Incoming>(1);
        assert!(forward_compositor(&tx, Line::Event("one".into())));
        assert!(!forward_compositor(&tx, Line::Event("two".into())));

        let closed = std::thread::spawn(move || {
            // The event already in the queue, then the close behind it.
            let _ = rx.recv();
            matches!(rx.recv(), Ok(Incoming::Compositor(Line::Closed)))
        });
        assert!(forward_compositor(&tx, Line::Closed));
        assert!(closed.join().expect("the queue reader"));
    }

    /// The reader is what decides a loss from a message, and a pipe is all it
    /// needs to say so: this is the fake transport, without a browser.
    #[test]
    fn the_devtools_reader_reports_a_pipe_that_closed() {
        let (read, write) = rustix::pipe::pipe().expect("a pipe");
        let (tx, rx) = mpsc::sync_channel(8);
        let reader = std::thread::spawn(move || {
            read_devtools(
                read,
                tx,
                Arc::new(AtomicBool::new(false)),
                Arc::new(AtomicBool::new(false)),
                Arc::new(AtomicBool::new(false)),
            )
        });

        let mut file = std::fs::File::from(write);
        file.write_all(b"{\"id\":1,\"result\":{}}\0")
            .expect("writing a message");
        let first = rx.recv().expect("the message");
        assert!(
            matches!(&first, Incoming::Cdp(value) if value["id"] == 1),
            "the message came through the pipe intact"
        );

        // The browser going away is the end of the reader, and it has to be
        // reported as a loss rather than as a closed channel: the main loop
        // restarts a browser and does nothing at all about a dead channel.
        drop(file);
        assert!(matches!(rx.recv(), Ok(Incoming::Lost(Lost::Closed))));
        reader.join().expect("the reader");
    }

    /// The reader on a queue that is already full, so whatever it reads is
    /// dropped as the main loop falls behind.
    ///
    /// Nothing is received from the queue here: a `recv` frees the slot that
    /// makes the drop a drop, and the reader blocks handing the loss over to
    /// that same queue. The callers watch a flag instead and let the reader go
    /// with `drop(rx)`.
    fn full_queue_reader(
        message: &[u8],
    ) -> (
        mpsc::Receiver<Incoming>,
        std::thread::JoinHandle<()>,
        Arc<AtomicBool>,
        Arc<AtomicBool>,
    ) {
        let (read, write) = rustix::pipe::pipe().expect("a pipe");
        let (tx, rx) = mpsc::sync_channel::<Incoming>(1);
        assert!(tx
            .try_send(Incoming::Compositor(Line::Event("fills the queue".into())))
            .is_ok());

        // Written before the reader starts, so the message is waiting in the
        // pipe rather than racing the thread that reads it.
        let mut file = std::fs::File::from(write);
        let mut bytes = message.to_vec();
        bytes.push(0);
        file.write_all(&bytes).expect("writing a message");
        drop(file);

        let reply_lost = Arc::new(AtomicBool::new(false));
        let drop_warned = Arc::new(AtomicBool::new(false));
        let reported = Arc::clone(&reply_lost);
        let warned = Arc::clone(&drop_warned);
        let reader = std::thread::spawn(move || {
            read_devtools(read, tx, Arc::new(AtomicBool::new(false)), warned, reported)
        });
        (rx, reader, reply_lost, drop_warned)
    }

    /// Wait for a flag the reader sets before it blocks on the full queue.
    fn set_within(flag: &AtomicBool) -> bool {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !flag.load(Ordering::Acquire) {
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        true
    }

    /// A reply the queue could not take will not come again, and the reply that
    /// installs the bridge is the one that matters: the reader says so.
    #[test]
    fn a_dropped_reply_is_reported_to_the_session() {
        let (rx, reader, reply_lost, _) =
            full_queue_reader(b"{\"id\":2,\"result\":{\"sessionId\":\"S1\"}}");
        assert!(
            set_within(&reply_lost),
            "the dropped reply is what the session has to hear about"
        );
        drop(rx);
        reader.join().expect("the reader");
    }

    /// An event the queue could not take is one the browser will send again;
    /// only a lost answer is news. The reader warning about the drop at all is
    /// what says it has been through the message.
    #[test]
    fn a_dropped_event_is_not_reported_as_a_lost_reply() {
        let (rx, reader, reply_lost, drop_warned) =
            full_queue_reader(b"{\"method\":\"Runtime.consoleAPICalled\"}");
        assert!(set_within(&drop_warned), "the event was dropped");
        assert!(!reply_lost.load(Ordering::Acquire));
        drop(rx);
        reader.join().expect("the reader");
    }

    #[test]
    fn the_backoff_starts_quick_doubles_and_is_bounded() {
        assert_eq!(delay_for(0), RECONNECT_BACKOFF);
        assert_eq!(delay_for(1), RECONNECT_BACKOFF * 2);
        assert!(delay_for(1) > delay_for(0));
        assert!(delay_for(2) > delay_for(1));
        assert_eq!(delay_for(100), RECONNECT_CAP);
    }

    #[test]
    fn the_backoff_gives_up_at_the_cap_and_a_live_page_starts_it_over() {
        let mut backoff = Backoff::default();
        let waits: Vec<Duration> = std::iter::from_fn(|| backoff.next()).collect();
        assert_eq!(waits.len(), RECONNECT_LIMIT as usize);
        assert_eq!(backoff.attempts(), RECONNECT_LIMIT);
        assert_eq!(backoff.next(), None, "the budget is spent");

        backoff.reset();
        assert_eq!(backoff.next(), Some(RECONNECT_BACKOFF));
    }
}
