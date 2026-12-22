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
use std::os::fd::{AsRawFd as _, BorrowedFd, FromRawFd as _, OwnedFd, RawFd};
use std::path::Path;
use std::process::{Child, Command};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

use anyhow::{anyhow, Context as _, Result};
use serde_json::Value;

use viewport_shell_bridge::cdp::{loss_of, CdpSession, CdpSink, Loss};
use viewport_shell_bridge::{
    env_flag, extra_args_env, init_tracing, Line, Options, PrivateDir, Sender, DEFAULT_QUEUE_LIMIT,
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
    /// Writing to it failed. The session's own commands go through the same
    /// pipe, so a refused write is this same loss — the browser is gone, and
    /// the loop has to restart it rather than exit on the error.
    Write(String),
}

impl std::fmt::Display for Lost {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Closed => f.write_str("the browser closed the pipe"),
            Self::Read(e) => write!(f, "reading the pipe failed: {e}"),
            Self::Write(e) => write!(f, "writing to the pipe failed: {e}"),
        }
    }
}

/// What the main loop is woken by.
enum Incoming {
    /// A DevTools message from the browser, tagged with the reader that saw
    /// it.
    Cdp(u64, Value),
    /// A line from the compositor, or its socket closing.
    Compositor(Line),
    /// The browser's half of the DevTools pipe ended, tagged with the reader
    /// that saw it.
    ///
    /// The tag matters: a reader whose browser has already been replaced can
    /// still be blocked handing its loss over a full channel, and that loss
    /// arrives *after* the replacement's messages. Without the tag the loop
    /// would take it for the browser running now — stopping the replacement
    /// at best, and at worst concluding that this process cannot bring a
    /// browser back from a loss that belonged to the one it already replaced.
    Lost(u64, Lost),
}

/// Hand one compositor line to the main loop, without letting a flood grow
/// the channel.
///
/// The socket reader cannot block: the compositor drops a shell that stops
/// reading its socket. A full queue therefore drops an event, which is the
/// same choice the pre-attach queue below makes. `Line::Closed` is not one of
/// a run of events — it is the session ending — so it waits for a slot
/// instead of being the message a full queue swallows. `shell.reload` is the
/// same: the UI is behind most often while it is busy with the layout or reload
/// that asked for one, and dropping it leaves the old page running.
fn forward_compositor(tx: &mpsc::SyncSender<Incoming>, line: Line) -> bool {
    match line {
        Line::Closed => tx.send(Incoming::Compositor(Line::Closed)).is_ok(),
        Line::Event(json) if viewport_shell_bridge::is_reload(&json) => {
            tx.send(Incoming::Compositor(Line::Event(json))).is_ok()
        }
        event => tx.try_send(Incoming::Compositor(event)).is_ok(),
    }
}

/// Set once a full inbound queue episode has warned, cleared when a line gets
/// through again.
///
/// The reader callback runs per dropped line: a wedged page behind a busy
/// desktop keeps the queue full and used to emit one warning per event,
/// hundreds a second, adding log-IO pressure precisely during the stall. One
/// warning per episode says the same thing without the flood; a line getting
/// through ends the episode, so a later stall is still reported once.
static QUEUE_FULL_WARNED: AtomicBool = AtomicBool::new(false);

/// Whether a dropped line is the first of a full-queue episode and should be
/// logged; the rest of that episode stay quiet.
fn warn_queue_full(warned: &AtomicBool) -> bool {
    !warned.swap(true, Ordering::Relaxed)
}

/// A line got through the inbound queue again, ending any full-queue episode.
fn note_queue_drained(warned: &AtomicBool) {
    if warned.load(Ordering::Relaxed) {
        warned.store(false, Ordering::Relaxed);
    }
}

/// The loss flags for one browser generation.
///
/// Each generation gets its own `AtomicU8`. `start_over` swaps in a fresh slot
/// instead of clearing a shared one, so the reader of a browser already
/// replaced — which can still be blocked handing its loss over — writes only to
/// the slot of the generation it belonged to and cannot poison the running
/// session.
struct LossSlot {
    bits: Arc<AtomicU8>,
}

impl LossSlot {
    fn new() -> Self {
        Self {
            bits: Arc::new(AtomicU8::new(0)),
        }
    }

    /// The hand-off the reader of this generation writes its losses into.
    fn reader(&self) -> Arc<AtomicU8> {
        Arc::clone(&self.bits)
    }

    /// Take the set of losses reported for this generation, if any.
    fn take(&self) -> Option<Loss> {
        let bits = self.bits.swap(0, Ordering::AcqRel);
        let loss = Loss::from_bits(bits);
        (!loss.is_nothing()).then_some(loss)
    }

    /// Forget what this generation's reader reported.
    fn clear(&self) {
        self.bits.store(0, Ordering::Release);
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
    // What the reader had to drop, as the obligations each loss left behind
    // (`viewport_shell_bridge::cdp::Loss`). One flag for all of them: the
    // main loop takes the whole set and answers each obligation, and a
    // message dropped while the loop is busy must not be lost between two
    // flags that were read separately. Scoped to the browser generation it
    // was reported for, so a reader of a replaced browser cannot write into
    // the session that took its place.
    let loss = LossSlot::new();
    let devtools_drop_warned = Arc::new(AtomicBool::new(false));

    browser.read_into(
        0,
        tx.clone(),
        loss.reader(),
        Arc::clone(&devtools_drop_warned),
    )?;
    let out = {
        let tx = tx.clone();
        viewport_shell_bridge::connect(&options.socket, move |line| {
            if forward_compositor(&tx, line) {
                note_queue_drained(&QUEUE_FULL_WARNED);
            } else if warn_queue_full(&QUEUE_FULL_WARNED) {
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
        // The browser `read_into` above is attached, and the first restart is
        // the start after it.
        generation: 0,
        loss,
        drop_warned: devtools_drop_warned,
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
    /// Which browser start the reader is on.
    ///
    /// Every message the DevTools reader sends names it, so a report from the
    /// reader of a browser that has already been replaced is ignored instead
    /// of being taken for news about the one running now.
    generation: u64,
    /// What the reader had to drop for this browser generation, as the set of
    /// recovery obligations those losses left; see [`Loss`].
    loss: LossSlot,
    /// Set by the reader the first time a DevTools message was dropped.
    drop_warned: Arc<AtomicBool>,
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
        //
        // A browser that will not take its first command is the same pipe
        // every other write goes through: the loop restarts it rather than
        // giving up before the loop has run.
        let started = self.session.start(&mut self.browser);
        if let Step::Stop = self.settled(started)? {
            return Ok(());
        }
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
                    // An expired deadline is a deadline that ran out, whether
                    // or not the channel has messages waiting: `recv_timeout`
                    // with no time left would hand back a queued event instead
                    // of timing out, and the recovery the deadline exists for
                    // would be put off for as long as the desktop kept
                    // talking — for ever, on a desktop that never stops.
                    let Some(left) = time_left(deadline, Instant::now()) else {
                        return Err(self.deadline_exceeded(deadline));
                    };
                    match self.rx.recv_timeout(left) {
                        Ok(event) => event,
                        Err(mpsc::RecvTimeoutError::Timeout) => {
                            return Err(self.deadline_exceeded(deadline));
                        }
                        Err(mpsc::RecvTimeoutError::Disconnected) => return Ok(()),
                    }
                }
                None => match self.rx.recv() {
                    Ok(event) => event,
                    Err(_) => return Ok(()),
                },
            };
            if let Step::Stop = self.recover_losses()? {
                return Ok(());
            }
            match event {
                // The reader of a browser this process has already replaced.
                // Its pipe ending is not news about the one running now.
                Incoming::Lost(generation, cause) if generation != self.generation => {
                    tracing::debug!("ignoring a devtools loss from a replaced browser ({cause})");
                }
                Incoming::Lost(_, cause) => {
                    if let Step::Stop = self.lost(cause)? {
                        return Ok(());
                    }
                }
                Incoming::Compositor(Line::Closed) => {
                    tracing::info!("the compositor closed the socket; stopping");
                    return Ok(());
                }
                Incoming::Compositor(Line::Event(json)) => {
                    let handled = self
                        .session
                        .handle_compositor_event(&mut self.browser, json);
                    if let Step::Stop = self.settled(handled)? {
                        return Ok(());
                    }
                }
                // A message from a browser this process has replaced is not
                // this session's to act on.
                Incoming::Cdp(generation, _) if generation != self.generation => {}
                Incoming::Cdp(_, message) => {
                    let handled = self
                        .session
                        .handle_cdp(&mut self.browser, &self.out, message);
                    if let Step::Stop = self.settled(handled)? {
                        return Ok(());
                    }
                }
            }
            if self.session.is_ready() {
                // A page that is up and being evaluated into ends the run of
                // losses: the next one starts its waits over, whatever restart
                // produced this page has arrived, and its deadline is done.
                self.backoff.reset();
                self.restart_pending = false;
                self.restart_deadline = None;
            } else if self.session.attach_exhausted() && self.restart_deadline.is_none() {
                // The browser refused every attach, or its reply cost the
                // bridge its install, and nothing will ask again on its
                // own: the announcements that restart the count may never
                // come, so this is the last signal there will be. Arm the
                // recovery deadline — a page announcement genuinely on its
                // way still has its window, and when it lapses the exit
                // below hands the shell to the compositor for a fresh
                // process, instead of waiting for ever while the queue
                // sheds.
                //
                // Only a deadline that is *absent* is armed: one that has
                // expired has to stay expired, or every queued message that
                // woke the loop would push the exit another fifteen seconds
                // out.
                self.restart_deadline = Some(Instant::now() + ATTACH_SETTLE);
            }
        }
    }

    /// Take the set of losses the reader has reported, if any.
    fn take_loss(&self) -> Option<Loss> {
        self.loss.take()
    }

    /// Ask the session to recover from what the reader had to drop.
    fn recover_losses(&mut self) -> Result<Step> {
        let Some(loss) = self.take_loss() else {
            return Ok(Step::Continue);
        };
        let handled = self.session.handle_loss(&mut self.browser, loss);
        self.settled(handled)
    }

    /// Answer a session step that could not be written.
    ///
    /// The error a `CdpSink` reports is a write that failed, and only one
    /// thing answers it — the same restart a read that failed gets. Returning
    /// it from the loop instead skipped [`Shell::lost`] entirely: the shell
    /// died with an error and never said what it was for, and the session
    /// state a restart would have rebuilt was left behind.
    fn settled(&mut self, result: Result<()>) -> Result<Step> {
        match result {
            Ok(()) => Ok(Step::Continue),
            Err(error) => {
                tracing::error!("writing to the browser failed ({error:#})");
                self.lost(Lost::Write(error.to_string()))
            }
        }
    }

    /// The error a browser that has to show a page by `deadline` and has not
    /// is reported as.
    fn deadline_exceeded(&self, deadline: Instant) -> anyhow::Error {
        let dropped = self.session.queued_dropped();
        let shed = if dropped > 0 {
            format!(", after shedding {dropped} queued compositor event(s)")
        } else {
            String::new()
        };
        anyhow!(
            "the browser this process started has not shown a page within {:?}{shed} {} and has \
             not exited; the compositor starts a new shell process",
            self.has_to_show_a_page_by(deadline),
            if self.session.attach_exhausted() {
                "— the browser exhausted its attach attempts"
            } else {
                ""
            },
        )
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
        // What the reader of *this* browser reported belongs to the document
        // that went with it. Answered against the browser that comes next it
        // would ask for a frame tree, or a probe, before anything is
        // attached — and a reply that was dropped before the loss was about
        // a reply nothing is waiting on any more.
        self.loss.clear();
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
    ///
    /// The reader gets the next generation, so whatever the reader of the
    /// browser being replaced is still holding cannot be taken for news about
    /// this one — including the loss it may be blocked handing over.
    fn start_over(&mut self) -> Result<()> {
        self.generation = self.generation.wrapping_add(1);
        // Fresh loss and warning flags for the new generation: the old
        // reader still holds its own copies and can only write to those, so
        // a stale loss cannot poison this browser and a stale drop warning
        // cannot silence this browser's first.
        self.loss = LossSlot::new();
        self.drop_warned = Arc::new(AtomicBool::new(false));
        self.browser.read_into(
            self.generation,
            self.tx.clone(),
            self.loss.reader(),
            Arc::clone(&self.drop_warned),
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
                        if self
                            .session
                            .handle_compositor_event(&mut self.browser, json)
                            .is_err()
                        {
                            // There is no browser to write to until this wait
                            // is over, so a refused write here is the state
                            // the wait exists in, not a loss: the events that
                            // arrived are queued in the session and the next
                            // browser takes them.
                            tracing::debug!(
                                "a compositor event arrived while waiting for the browser; \
                                 nothing to write it to yet"
                            );
                        }
                    }
                    Incoming::Compositor(Line::Closed) => {
                        tracing::info!("the compositor closed the socket; stopping");
                        return Ok(Wait::Stop);
                    }
                    // Nothing is reading the pipe any more, and anything that
                    // arrived before the loss belongs to the session that is
                    // gone. The reader's own report was the loss.
                    Incoming::Cdp(..) | Incoming::Lost(..) => {}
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
///
/// Every message it sends names `generation`, the browser start it belongs
/// to, so the main loop can tell the reader of a browser it has already
/// replaced from the one running now.
fn read_devtools(
    read: OwnedFd,
    generation: u64,
    tx: mpsc::SyncSender<Incoming>,
    loss: Arc<AtomicU8>,
    drop_warned: Arc<AtomicBool>,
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
            let reported = loss.fetch_or(Loss::FRAME_STATE.bits(), Ordering::AcqRel);
            if reported & Loss::FRAME_STATE.bits() == 0 {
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
                Ok(value) => match tx.try_send(Incoming::Cdp(generation, value)) {
                    Ok(()) => {}
                    // The main loop is behind. Dropping here is what keeps
                    // this thread draining the browser's pipe, which is what
                    // lets a browser that is blocked writing finish and read
                    // commands again. What may not vanish unnoticed is every
                    // message only it can move: the frame bookkeeping, the
                    // load event, the execution context the bridge speaks
                    // through, and the two target messages that are the way
                    // into a page session. Losing one of those leaves the
                    // shell wedged for the life of the session, so the reader
                    // says which it was and the main loop asks for it again.
                    Err(mpsc::TrySendError::Full(message)) => {
                        let Incoming::Cdp(_, value) = message else {
                            // Only `Cdp` is sent here; another variant in a
                            // full queue cannot happen and has no policy to
                            // run.
                            return;
                        };
                        let dropped = loss_of(&value);
                        if dropped.is_nothing() {
                            if !drop_warned.swap(true, Ordering::Relaxed) {
                                tracing::warn!(
                                    "the shell's incoming queue is full; dropping a devtools message"
                                );
                            }
                        } else {
                            // The set, not one flag per kind: a message
                            // dropped here and another dropped a moment later
                            // are both this session's to answer, and reading
                            // two flags separately could lose one of them.
                            loss.fetch_or(dropped.bits(), Ordering::AcqRel);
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
    let _ = tx.send(Incoming::Lost(generation, lost));
}

/// The descriptor Chromium reads DevTools commands from, fixed by
/// `--remote-debugging-pipe`.
const CDP_READ_FD: RawFd = 3;

/// The descriptor Chromium writes DevTools replies and events to, fixed by
/// `--remote-debugging-pipe`.
const CDP_WRITE_FD: RawFd = 4;

/// A pipe whose two ends are both close-on-exec.
///
/// Two pipes, because the protocol is full duplex and a pipe is not. The
/// close-on-exec flag is the difference between a browser that is asked to go
/// by closing the command pipe and one that has to be killed three seconds
/// later: an inherited copy of the write end keeps the pipe open from the
/// browser's own side.
fn pipe_cloexec() -> rustix::io::Result<(OwnedFd, OwnedFd)> {
    rustix::pipe::pipe_with(rustix::pipe::PipeFlags::CLOEXEC)
}

/// Whether `fd` is one of the two descriptors the protocol travels over.
fn is_devtools_fd(fd: RawFd) -> bool {
    fd == CDP_READ_FD || fd == CDP_WRITE_FD
}

/// The descriptor the compositor passed this process as its Wayland
/// connection, if it named one.
fn wayland_socket_fd() -> Option<RawFd> {
    std::env::var("WAYLAND_SOCKET").ok()?.parse().ok()
}

/// Move a Wayland connection off the descriptors Chromium claims for the
/// DevTools protocol, and leave it inheritable at its new number.
///
/// The compositor hands the connection over as a descriptor number in
/// `WAYLAND_SOCKET`, so a shell process starts with it on whatever number the
/// compositor had free — the lowest ones included. The protocol's own fds are
/// the fixed 3 and 4, and the child-side `dup2` writes over both; a display
/// connection that was sitting there would be closed under the browser, which
/// then has no compositor to be the desktop on.
fn move_wayland_socket(fd: RawFd) -> Result<OwnedFd> {
    // SAFETY: the descriptor belongs to this process — it is the one the
    // compositor named — and borrowing it does not take ownership of it.
    let borrowed = unsafe { BorrowedFd::borrow_raw(fd) };
    // At least `CDP_WRITE_FD + 1` rather than "the next free number": a
    // duplicate at 0..=4 would be a number the child's `dup2` writes over.
    let moved = rustix::io::fcntl_dupfd_cloexec(borrowed, CDP_WRITE_FD + 1)
        .context("moving the compositor's wayland socket off the devtools descriptors")?;
    // Inheritable again: it is handed over by number, and a close-on-exec
    // duplicate would be gone before libwayland could read the variable.
    rustix::io::fcntl_setfd(&moved, rustix::io::FdFlags::empty())
        .context("making the moved wayland socket inheritable")?;
    Ok(moved)
}

/// Put the protocol's two ends on the descriptors Chromium expects, in the
/// child between `fork` and `exec`.
///
/// Both ends are moved above the two destinations first. An end that already
/// sits on 3 or 4 — either can, since the pipes are made from the lowest free
/// descriptors — would otherwise be overwritten by the other end's `dup2`,
/// and an end that is already the right number would keep its
/// close-on-exec flag, because `dup2(fd, fd)` does not change one, and be
/// gone by the time the browser looked.
///
/// Async-signal-safe: `fcntl` and `dup2` only, no allocation and no locks.
fn enter_devtools_fds(child_read: RawFd, child_write: RawFd) -> std::io::Result<()> {
    // SAFETY: both descriptors are this process's own pipe ends, still open
    // at this point, and borrowing them does not take ownership.
    let read = unsafe { BorrowedFd::borrow_raw(child_read) };
    let write = unsafe { BorrowedFd::borrow_raw(child_write) };
    let read = rustix::io::fcntl_dupfd_cloexec(read, CDP_WRITE_FD + 1)?;
    let write = rustix::io::fcntl_dupfd_cloexec(write, CDP_WRITE_FD + 1)?;

    // Owned only so that `dup2` will take them as a destination. Forgotten
    // rather than dropped: dropping closes the very descriptors this just set
    // up, and the exec is next. The duplicates above are close-on-exec, so
    // `dup2` is what leaves the destinations inheritable, and the duplicates
    // themselves go with the exec.
    //
    // SAFETY: 3 and 4 are the protocol's own descriptors, written here by the
    // `dup2` calls below and never dropped (`forget`), so nothing else is
    // closed by owning them for this moment.
    let mut three = unsafe { OwnedFd::from_raw_fd(CDP_READ_FD) };
    let mut four = unsafe { OwnedFd::from_raw_fd(CDP_WRITE_FD) };
    let result =
        rustix::io::dup2(&read, &mut three).and_then(|()| rustix::io::dup2(&write, &mut four));
    std::mem::forget(three);
    std::mem::forget(four);
    result.map_err(std::io::Error::from)
}

/// How long is left of `deadline`, or `None` once it has passed.
///
/// A passed deadline is not a zero-length wait: `recv_timeout` with no time
/// left still hands back a message that is already queued, and a recovery
/// deadline that every queued message postponed is one that never expires on
/// a desktop that never stops talking.
fn time_left(deadline: Instant, now: Instant) -> Option<Duration> {
    let left = deadline.saturating_duration_since(now);
    (!left.is_zero()).then_some(left)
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
        // Both pipes, close-on-exec: neither end may leak into the browser.
        //
        // Leaked, the command pipe's *write* end is the worst of the two: the
        // browser holds a copy of it, so closing ours in `stop()` never
        // delivers the EOF that asks it to exit — every restart waits out its
        // three seconds and kills a browser that would have shut down on its
        // own, and the timeout path can leave two browsers on one profile.
        let (to_browser_read, to_browser_write) =
            pipe_cloexec().context("making the command pipe")?;
        let (from_browser_read, from_browser_write) =
            pipe_cloexec().context("making the event pipe")?;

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
        // against one whose engine runs its GPU work elsewhere. `=0` means
        // the switch is off, the same as everywhere else in this environment.
        if !env_flag("VIEWPORT_CHROMIUM_GPU_PROCESS") {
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
        // The compositor hands the shell its Wayland connection *by number*,
        // and the numbers the browser is given for the protocol are the
        // fixed 3 and 4. A connection that happens to sit on one of those is
        // moved above them and the variable rewritten, because the `dup2`
        // below would otherwise close the browser's only display — the fd is
        // inherited with close-on-exec already cleared, and nothing else in
        // this process holds it.
        let wayland = wayland_socket_fd();
        let moved_wayland = match wayland {
            Some(fd) if is_devtools_fd(fd) => {
                let moved = move_wayland_socket(fd)?;
                command.env("WAYLAND_SOCKET", moved.as_raw_fd().to_string());
                // The browser is handed the moved duplicate by number. The
                // original would only be a second descriptor for the same
                // connection — a socket nothing closes on the browser's side —
                // so it is marked close-on-exec for the child too, which at
                // fork shares this descriptor's flags.
                //
                // SAFETY: the descriptor is the one the compositor named, and
                // borrowing it does not take ownership.
                rustix::io::fcntl_setfd(
                    unsafe { BorrowedFd::borrow_raw(fd) },
                    rustix::io::FdFlags::CLOEXEC,
                )
                .context("closing the original wayland socket in the browser")?;
                Some(moved)
            }
            _ => None,
        };
        // SAFETY: `enter_devtools_fds` is async-signal-safe — `fcntl` and
        // `dup2` only — which is the whole requirement on a `pre_exec`
        // closure. Nothing there allocates or takes a lock.
        unsafe {
            use std::os::unix::process::CommandExt as _;
            command.pre_exec(move || enter_devtools_fds(child_read, child_write));
        }

        let child = command
            .spawn()
            .with_context(|| format!("starting {binary}"))?;
        // The child has its own copy of the moved connection now; this one
        // only had to stay open until the fork.
        drop(moved_wayland);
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
        generation: u64,
        tx: mpsc::SyncSender<Incoming>,
        loss: Arc<AtomicU8>,
        drop_warned: Arc<AtomicBool>,
    ) -> Result<()> {
        let read = self
            .read
            .take()
            .ok_or_else(|| anyhow!("the event pipe is already being read"))?;
        std::thread::Builder::new()
            .name("devtools".into())
            .spawn(move || read_devtools(read, generation, tx, loss, drop_warned))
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

    /// A full inbound queue is most likely exactly when the UI is busy with
    /// the layout or reload that asked for a reload. Dropping that line leaves
    /// the page stale, so it waits for a slot behind the ordinary event; the
    /// ordinary event still drops when there is no room.
    #[test]
    fn a_full_inbound_queue_keeps_a_reload_instead_of_dropping_it() {
        let (tx, rx) = mpsc::sync_channel::<Incoming>(1);
        assert!(forward_compositor(&tx, Line::Event("one".into())));
        assert!(!forward_compositor(&tx, Line::Event("two".into())));

        let drainer = std::thread::spawn(move || {
            let _ = rx.recv();
            match rx.recv() {
                Ok(Incoming::Compositor(Line::Event(json))) => json,
                _ => panic!("the reload was not the next line"),
            }
        });
        assert!(forward_compositor(
            &tx,
            Line::Event(r#"{"type":"shell.reload"}"#.into())
        ));
        let reload = drainer.join().expect("the queue reader");
        assert_eq!(reload, r#"{"type":"shell.reload"}"#);
    }

    /// A reader belonging to a browser already replaced still holds the loss
    /// slot it was started with. Starting over swaps in a fresh slot, so a
    /// loss that arrives late from the old reader — after the generation tag
    /// on its channel message has already been ignored — cannot trigger a
    /// frame probe or reload on the new session.
    #[test]
    fn a_stale_readers_loss_cannot_poison_the_new_generation() {
        let mut loss = LossSlot::new();
        let old_reader = loss.reader();
        // start_over: a new generation gets a slot of its own.
        loss = LossSlot::new();
        let current_reader = loss.reader();

        old_reader.fetch_or(Loss::LOAD_EVENT.bits(), Ordering::AcqRel);
        assert!(
            loss.take().is_none(),
            "a loss from the replaced browser was reported on the new session"
        );

        current_reader.fetch_or(Loss::REPLY.bits(), Ordering::AcqRel);
        assert_eq!(
            loss.take(),
            Some(Loss::REPLY),
            "the running generation's own loss must still be delivered"
        );
        assert!(loss.take().is_none(), "taking a loss clears it");
    }

    /// A wedged page behind a busy desktop keeps the reader queue full: the
    /// warning has to fire once for the episode, not once per dropped event,
    /// and fire again only after a line gets through and a new stall starts.
    #[test]
    fn a_full_inbound_queue_warns_once_per_episode() {
        let warned = AtomicBool::new(false);
        assert!(
            warn_queue_full(&warned),
            "the first drop of a full-queue episode is worth a warning"
        );
        assert!(
            !warn_queue_full(&warned),
            "the rest of the same episode must stay quiet"
        );
        assert!(!warn_queue_full(&warned));

        // A line gets through, so the queue is no longer full: the next stall
        // is a new episode and warns again.
        note_queue_drained(&warned);
        assert!(warn_queue_full(&warned));
        assert!(!warn_queue_full(&warned));

        // Resetting a queue that was never full is a no-op as well.
        let fresh = AtomicBool::new(false);
        note_queue_drained(&fresh);
        assert!(warn_queue_full(&fresh));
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
                7,
                tx,
                Arc::new(AtomicU8::new(0)),
                Arc::new(AtomicBool::new(false)),
            )
        });

        let mut file = std::fs::File::from(write);
        file.write_all(b"{\"id\":1,\"result\":{}}\0")
            .expect("writing a message");
        let first = rx.recv().expect("the message");
        assert!(
            matches!(&first, Incoming::Cdp(7, value) if value["id"] == 1),
            "the message came through the pipe intact, tagged with its reader"
        );

        // The browser going away is the end of the reader, and it has to be
        // reported as a loss rather than as a closed channel: the main loop
        // restarts a browser and does nothing at all about a dead channel.
        drop(file);
        assert!(matches!(rx.recv(), Ok(Incoming::Lost(7, Lost::Closed))));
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
        Arc<AtomicU8>,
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

        let loss = Arc::new(AtomicU8::new(0));
        let drop_warned = Arc::new(AtomicBool::new(false));
        let reported = Arc::clone(&loss);
        let warned = Arc::clone(&drop_warned);
        let reader = std::thread::spawn(move || read_devtools(read, 0, tx, reported, warned));
        (rx, reader, loss, drop_warned)
    }

    /// Wait for the reader to report something before it blocks on the full
    /// queue.
    fn set_within(reported: impl Fn() -> bool) -> bool {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !reported() {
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
        let (rx, reader, loss, _) =
            full_queue_reader(b"{\"id\":2,\"result\":{\"sessionId\":\"S1\"}}");
        assert!(
            set_within(|| loss.load(Ordering::Acquire) & Loss::REPLY.bits() != 0),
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
        let (rx, reader, loss, drop_warned) =
            full_queue_reader(b"{\"method\":\"Runtime.consoleAPICalled\"}");
        assert!(
            set_within(|| drop_warned.load(Ordering::Acquire)),
            "the event was dropped"
        );
        assert_eq!(
            loss.load(Ordering::Acquire),
            0,
            "an event the browser will send again leaves no obligation"
        );
        drop(rx);
        reader.join().expect("the reader");
    }

    /// The events that only the dropped message could have moved are reported
    /// as the obligations they leave, not as a generic "a message was lost".
    ///
    /// Each of these used to leave the shell wedged for the life of the
    /// session: a lost load event left the gate shut with nothing to open it,
    /// a lost execution context left the bridge with no context to accept
    /// page messages from, and a lost detach or page announcement left no way
    /// back into a page session.
    #[test]
    fn a_dropped_lifecycle_message_is_reported_as_its_obligation() {
        for (message, loss) in [
            (br#"{"method":"Page.loadEventFired"}"#.as_slice(), Loss::LOAD_EVENT),
            (
                br#"{"method":"Runtime.executionContextCreated","params":{"context":{"id":1}}}"#
                    .as_slice(),
                Loss::CONTEXT,
            ),
            (
                br#"{"method":"Target.detachedFromTarget","params":{"sessionId":"S1"}}"#
                    .as_slice(),
                Loss::DETACH,
            ),
            (
                br#"{"method":"Target.targetCreated","params":{"targetInfo":{"targetId":"T1","type":"page"}}}"#
                    .as_slice(),
                Loss::PAGE_ANNOUNCEMENT,
            ),
            (
                br#"{"result":{"frameTree":{"frame":{"id":"main","url":"file:///shell/index.html"}}}}"#
                    .as_slice(),
                Loss::FRAME_STATE,
            ),
        ] {
            let (rx, reader, reported, _) = full_queue_reader(message);
            assert!(
                set_within(|| reported.load(Ordering::Acquire) & loss.bits() != 0),
                "{message:?} must report {loss:?}"
            );
            drop(rx);
            reader.join().expect("the reader");
        }
    }

    /// A deadline that has passed is over, however much the channel has
    /// waiting: `recv_timeout` with no time left would hand back a queued
    /// message, and the recovery deadline would be postponed by every event
    /// the desktop sent.
    #[test]
    fn an_expired_deadline_is_over_and_not_a_zero_length_wait() {
        let now = Instant::now();
        assert_eq!(
            time_left(now + Duration::from_secs(1), now),
            Some(Duration::from_secs(1))
        );
        assert_eq!(time_left(now, now), None, "a deadline that has arrived");
        assert_eq!(
            time_left(now - Duration::from_secs(1), now),
            None,
            "a deadline that has passed"
        );
    }

    /// The pipes are close-on-exec, and both ends say so: an inherited write
    /// end is a browser that never sees its command pipe close.
    #[test]
    fn the_protocol_pipes_are_close_on_exec() {
        let (read, write) = pipe_cloexec().expect("a pipe");
        for fd in [&read, &write] {
            let flags = rustix::io::fcntl_getfd(fd).expect("the descriptor flags");
            assert!(flags.contains(rustix::io::FdFlags::CLOEXEC), "{fd:?}");
        }
    }

    /// A Wayland connection the compositor happened to leave on one of the
    /// protocol's own descriptors is moved above them, and stays inheritable:
    /// the browser is told its number through the environment.
    #[test]
    fn a_moved_wayland_socket_is_above_the_devtools_fds_and_inheritable() {
        let (read, write) = rustix::pipe::pipe().expect("a pipe");
        let moved = move_wayland_socket(read.as_raw_fd()).expect("moved");
        assert!(
            moved.as_raw_fd() > CDP_WRITE_FD,
            "the duplicate cannot sit on a descriptor the child's dup2 writes over"
        );
        let flags = rustix::io::fcntl_getfd(&moved).expect("the descriptor flags");
        assert!(
            !flags.contains(rustix::io::FdFlags::CLOEXEC),
            "a close-on-exec duplicate would be gone before libwayland read the variable"
        );
        assert!(is_devtools_fd(CDP_READ_FD) && is_devtools_fd(CDP_WRITE_FD));
        assert!(!is_devtools_fd(CDP_WRITE_FD + 1));

        // Same open file description: what one end writes, the other reads.
        std::fs::File::from(write)
            .write_all(b"x")
            .expect("writing the original end");
        let mut byte = [0u8; 1];
        std::fs::File::from(moved)
            .read_exact(&mut byte)
            .expect("reading the duplicate");
        assert_eq!(&byte, b"x");
    }

    /// Put the two pipe ends exactly where a naive `dup2` does the most
    /// damage: the write end on 3, which `dup2(read, 3)` would overwrite, and
    /// the read end on 4.
    fn arrange_worst_case(read: RawFd, write: RawFd) -> std::io::Result<()> {
        // SAFETY: both are this test process's own pipe ends, still open, and
        // borrowing them does not take ownership.
        let (read, write) =
            unsafe { (BorrowedFd::borrow_raw(read), BorrowedFd::borrow_raw(write)) };
        let read = rustix::io::fcntl_dupfd_cloexec(read, 10)?;
        let write = rustix::io::fcntl_dupfd_cloexec(write, 10)?;
        // SAFETY: as in `enter_devtools_fds`: 3 and 4 are written by the
        // `dup2` calls below and forgotten rather than closed.
        let mut three = unsafe { OwnedFd::from_raw_fd(CDP_READ_FD) };
        let mut four = unsafe { OwnedFd::from_raw_fd(CDP_WRITE_FD) };
        let result =
            rustix::io::dup2(&write, &mut three).and_then(|()| rustix::io::dup2(&read, &mut four));
        std::mem::forget(three);
        std::mem::forget(four);
        result.map_err(std::io::Error::from)
    }

    /// The child's view of the two descriptors, without Chromium: `sh` copies
    /// fd 3 to fd 4, which is the shape of one round trip of the protocol.
    ///
    /// The sources are arranged as the worst case first — the write end on 3
    /// — because that is the arrangement the unconditional `dup2` broke: it
    /// overwrote the write end with the read end, and the browser's replies
    /// had nowhere to go.
    #[test]
    fn the_child_gets_the_protocol_on_three_and_four() {
        let shell = "/bin/sh";
        if !Path::new(shell).exists() {
            // Nothing to run the child as; the fd layout itself is covered by
            // the tests above.
            return;
        }

        let (to_browser_read, to_browser_write) = pipe_cloexec().expect("the command pipe");
        let (from_browser_read, from_browser_write) = pipe_cloexec().expect("the event pipe");
        let child_read = to_browser_read.as_raw_fd();
        let child_write = from_browser_write.as_raw_fd();

        let mut command = Command::new(shell);
        command
            .arg("-c")
            .arg(r#"IFS= read -r line <&3 && printf '%s\n' "$line" >&4"#);
        // SAFETY: both helpers are `fcntl`/`dup2` only, and neither allocates.
        unsafe {
            use std::os::unix::process::CommandExt as _;
            command.pre_exec(move || {
                arrange_worst_case(child_read, child_write)?;
                // After the arrangement the read end is 4 and the write end is
                // 3, which is the pair `enter_devtools_fds` has to put back
                // the right way round.
                enter_devtools_fds(CDP_WRITE_FD, CDP_READ_FD)
            });
        }
        let child = command.spawn().expect("starting /bin/sh");
        // The child's ends belong to the child once it is forked.
        drop(to_browser_read);
        drop(from_browser_write);

        let mut commands = std::fs::File::from(to_browser_write);
        commands
            .write_all(b"{\"id\":1}\n")
            .expect("writing a command to fd 3");
        use std::io::BufRead as _;
        let mut events = std::io::BufReader::new(std::fs::File::from(from_browser_read));
        let mut reply = String::new();
        events
            .read_line(&mut reply)
            .expect("reading the reply from fd 4");
        assert_eq!(reply, "{\"id\":1}\n", "fd 4 is the writable end");

        let mut child = child;
        let _ = child.wait();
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
