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

use std::io::{Read, Write};
use std::os::fd::{AsRawFd as _, OwnedFd};
use std::process::{Child, Command};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::time::Duration;

use anyhow::{anyhow, Context as _, Result};
use serde_json::{json, Value};

use viewport_shell_bridge::{
    extra_args_env, init_tracing, DocumentGuard, EventQueue, Line, Options, PrivateDir,
    DEFAULT_QUEUE_LIMIT,
};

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

    let mut browser = Browser::start(&options, profile.path())?;
    let result = run(&mut browser, &options);

    // Whatever happened, do not leave a browser running against a compositor
    // that is no longer listening to it. Stop the browser before `profile`
    // drops and deletes its user-data directory.
    browser.stop();
    result
}

/// What the main loop is woken by.
enum Incoming {
    /// A DevTools message from the browser.
    Cdp(Value),
    /// A line from the compositor, or its socket closing.
    Compositor(Line),
    /// The browser exited.
    Gone,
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

/// The session a reload has to be sent to, if there is one yet.
///
/// A reload is a control message, not page data: with no session to carry it
/// it must not be queued among the events (the queue would deliver it to the
/// page as a `CustomEvent` nobody handles). It is remembered instead and
/// replayed when the page attaches.
fn reload_target<'a>(session: Option<&'a str>, pending: &mut bool) -> Option<&'a str> {
    match session {
        Some(session) => Some(session),
        None => {
            *pending = true;
            None
        }
    }
}

/// DevTools command sink driven by [`ShellSession`].
trait CdpSink {
    fn send(&mut self, message: &Value) -> Result<()>;
}

impl CdpSink for Browser {
    fn send(&mut self, message: &Value) -> Result<()> {
        Browser::send(self, message)
    }
}

/// Page-to-compositor sink driven by [`ShellSession`].
trait OutboundSink {
    fn send(&self, json: String);
}

impl OutboundSink for viewport_shell_bridge::Sender {
    fn send(&self, json: String) {
        viewport_shell_bridge::Sender::send(self, json);
    }
}

/// State machine for one DevTools-driven Chromium shell session.
///
/// Tracks target attachment, document origin/load gating, pre-load event
/// queueing, deferred reloads, and stale-guard recovery without touching the
/// process transport directly.
struct ShellSession {
    /// Origin and load gate for the current shell document. The load half of
    /// `ready` is tracked by the gate inside, so no bookkeeping message can
    /// open it: see `LoadGate` for the race this closes.
    doc: DocumentGuard,
    /// One line per session when a message is refused, not one per message:
    /// a subframe that keeps trying must not become the log.
    warned_drop: bool,
    /// Attached CDP page session id, once `Target.attachToTarget` succeeds.
    session: Option<String>,
    /// Chromium announces more than one target and the reply to an attach does
    /// not arrive before the next announcement does. Without this the shell
    /// attaches to the page three times over, installs the bridge three times,
    /// and every message the page sends arrives in triplicate.
    attaching: bool,
    /// Whether compositor events can be evaluated directly into the page.
    ready: bool,
    /// Compositor events waiting until the shell document is attached and loaded.
    queued: EventQueue,
    /// A reload that arrived before there was a session to send it to. The
    /// message is not page data and must not be queued as if it were; it is
    /// replayed once the page is attached.
    pending_reload: bool,
    /// Set when a DevTools frame message was dropped: events wait until a
    /// fresh frame tree names the document again.
    waiting_for_url: bool,
    next_id: i64,
}

impl ShellSession {
    fn new() -> Self {
        Self {
            doc: DocumentGuard::default(),
            warned_drop: false,
            session: None,
            attaching: false,
            ready: false,
            queued: EventQueue::with_default_limit(),
            pending_reload: false,
            waiting_for_url: false,
            next_id: 1,
        }
    }

    /// Ask Chromium to announce the `--app` page target.
    fn start(&mut self, sink: &mut impl CdpSink) -> Result<()> {
        sink.send(&json!({
            "id": take(&mut self.next_id),
            "method": "Target.setDiscoverTargets",
            "params": {"discover": true},
        }))
    }

    /// Fail closed after a guard-critical DevTools message was dropped under
    /// load: forget the URL, hold events, and ask for a fresh frame tree.
    fn handle_stale_guard(&mut self, sink: &mut impl CdpSink) -> Result<()> {
        self.doc.guard.forget_url();
        self.ready = false;
        self.waiting_for_url = true;
        tracing::warn!("the shell's frame state is stale; waiting for a fresh frame tree");
        if let Some(session) = self.session.as_deref() {
            Self::call_session(
                &mut self.next_id,
                sink,
                session,
                "Page.getFrameTree",
                json!({}),
            )?;
        }
        Ok(())
    }

    fn handle_compositor_event(&mut self, sink: &mut impl CdpSink, json: String) -> Result<()> {
        if !self.doc.guard.events_allowed() {
            if !self.warned_drop {
                self.warned_drop = true;
                tracing::warn!(
                    "dropping a compositor event: the shell left the allowed \
                     origin; set {}=1 to allow a remote shell",
                    viewport_ipc::js::ALLOW_REMOTE_SHELL_ENV
                );
            }
            return Ok(());
        }
        if viewport_shell_bridge::is_reload(&json) {
            tracing::info!("reloading the shell");
            return self.trigger_reload(sink);
        }
        if self.waiting_for_url {
            // A frame message was dropped; keep the event, bounded,
            // until a fresh frame tree says which document it is for.
            self.queued.push(json);
            return Ok(());
        }
        match (self.ready, self.session.as_deref()) {
            (true, Some(session)) => Self::evaluate_session(
                &mut self.next_id,
                sink,
                session,
                &viewport_ipc::js::dispatch(&json),
            ),
            _ => {
                self.queued.push(json);
                Ok(())
            }
        }
    }

    fn handle_cdp(
        &mut self,
        sink: &mut impl CdpSink,
        out: &impl OutboundSink,
        message: Value,
    ) -> Result<()> {
        if let Some(id) = attached_session(&message) {
            tracing::info!("attached to the page");
            self.install_bridge(sink, &id)?;
            self.session = Some(id);
            self.attaching = false;
            if self.pending_reload {
                // A reload asked for while the page was still coming
                // up. The shim is installed above, so the document the
                // reload produces has it; the queued events wait for
                // its load event rather than going into the document
                // that is being replaced.
                self.trigger_reload(sink)?;
            } else {
                // Ready only once the document has actually loaded —
                // the gate opens on `Page.loadEventFired`, not on the
                // frame bookkeeping that named the URL. Until then
                // queued events wait rather than being evaluated into
                // a document that is still coming up; if the URL is
                // known and disallowed, the queue is dropped outright.
                self.sync_ready_and_drain(sink, true)?;
            }
            return Ok(());
        }

        if let Some(target) = page_target(&message) {
            if self.session.is_none() && !self.attaching {
                sink.send(&json!({
                    "id": take(&mut self.next_id),
                    "method": "Target.attachToTarget",
                    "params": {"targetId": target, "flatten": true},
                }))?;
                self.attaching = true;
            }
            return Ok(());
        }

        if self.doc.note(&message) {
            // The frame tree or a navigation just arrived. The URL is
            // now known, but the gate does not open on bookkeeping:
            // a committed navigation is not a loaded document, and
            // the queue waits for its load event. The gate wiring
            // itself rides the note — see `DocumentGuard::note`.
            self.sync_ready_and_drain(sink, false)?;
            return Ok(());
        }

        if let Some((payload, context_id)) = binding_called(&message) {
            if self.doc.guard.context_allows(Some(context_id)) && self.doc.guard.url_allows() {
                out.send(payload);
            } else if !self.warned_drop {
                self.warned_drop = true;
                tracing::warn!(
                    "dropping a page-to-compositor message: it did not come from \
                     the top frame's execution context, or the main frame's URL \
                     is not a file:/loopback origin; set {}=1 to allow a remote shell",
                    viewport_ipc::js::ALLOW_REMOTE_SHELL_ENV
                );
            }
            return Ok(());
        }

        // A document was replaced — a reload, or the shell navigating.
        // The shim is re-installed by `addScriptToEvaluateOnNewDocument`
        // before any of the page's own scripts run, so this only has to
        // let messages flow again.
        //
        // This is the one thing that opens the gate: the document has
        // loaded, its scripts have run, and the listener the events are
        // dispatched to exists.
        if message.get("method").and_then(Value::as_str) == Some("Page.loadEventFired") {
            self.doc.gate.load_event_fired();
            // The new document is up, so the events that arrived while
            // it was loading can go to it. The attach branch above
            // drains only on first attach, which a reload does not
            // produce, so without this every `config`,
            // `output.layout` and `session.restore` replay sent across
            // a reload sat in the queue for the life of the process.
            self.sync_ready_and_drain(sink, true)?;
            return Ok(());
        }

        if let Some(error) = message.get("error") {
            tracing::warn!("devtools refused a command: {error}");
        }
        Ok(())
    }

    fn trigger_reload(&mut self, sink: &mut impl CdpSink) -> Result<()> {
        if let Some(session) = reload_target(self.session.as_deref(), &mut self.pending_reload) {
            self.pending_reload = false;
            self.ready = false;
            self.doc.gate.reload_requested();
            Self::call_session(
                &mut self.next_id,
                sink,
                session,
                "Page.reload",
                json!({"ignoreCache": true}),
            )?;
        }
        Ok(())
    }

    fn sync_ready_and_drain(
        &mut self,
        sink: &mut impl CdpSink,
        drop_disallowed_queue: bool,
    ) -> Result<()> {
        if self.waiting_for_url && self.doc.guard.main_url.is_some() {
            self.waiting_for_url = false;
        }
        self.ready = self.session.is_some() && self.doc.gate.ready() && !self.waiting_for_url;
        if let Some(session) = self.session.as_deref() {
            if self.ready {
                Self::drain_queued(&mut self.next_id, sink, session, &mut self.queued)?;
            } else if drop_disallowed_queue
                && self.doc.guard.main_url.is_some()
                && !self.doc.guard.url_allows()
                && !self.waiting_for_url
            {
                self.queued.clear();
                tracing::warn!(
                    "dropping queued compositor events: the shell left the allowed origin"
                );
            }
        }
        Ok(())
    }

    /// Put the page-to-compositor half of the bridge in place, for this
    /// document and every document after it.
    fn install_bridge(&mut self, sink: &mut impl CdpSink, session: &str) -> Result<()> {
        Self::call_session(&mut self.next_id, sink, session, "Page.enable", json!({}))?;
        // The reply names the main frame; keep it, because execution contexts
        // carry a frame id and a subframe's context is not the shell's.
        Self::call_session(
            &mut self.next_id,
            sink,
            session,
            "Page.getFrameTree",
            json!({}),
        )?;
        Self::call_session(
            &mut self.next_id,
            sink,
            session,
            "Runtime.enable",
            json!({}),
        )?;
        // The outbound half: a real function in the page that calls back out
        // here with whatever string it is given.
        Self::call_session(
            &mut self.next_id,
            sink,
            session,
            "Runtime.addBinding",
            json!({"name": viewport_ipc::js::BINDING}),
        )?;
        // The name the shell actually reaches for, wrapped around that
        // function. On every new document, before any of the page's own scripts
        // run — `data/shell/state.js` reads the handler at load time, so
        // arriving late is the same as not arriving.
        Self::call_session(
            &mut self.next_id,
            sink,
            session,
            "Page.addScriptToEvaluateOnNewDocument",
            json!({"source": viewport_ipc::js::BRIDGE_SHIM}),
        )?;
        // And once for the document that is already loaded, which the line
        // above is too late for.
        Self::evaluate_session(
            &mut self.next_id,
            sink,
            session,
            viewport_ipc::js::BRIDGE_SHIM,
        )
    }

    /// Evaluate every queued compositor event into the page, in arrival order.
    fn drain_queued(
        next_id: &mut i64,
        sink: &mut impl CdpSink,
        session: &str,
        queued: &mut EventQueue,
    ) -> Result<()> {
        for json in queued.drain() {
            let script = viewport_ipc::js::dispatch(&json);
            Self::evaluate_session(next_id, sink, session, &script)?;
        }
        Ok(())
    }

    fn call_session(
        next_id: &mut i64,
        sink: &mut impl CdpSink,
        session: &str,
        method: &str,
        params: Value,
    ) -> Result<()> {
        sink.send(&json!({
            "id": take(next_id),
            "sessionId": session,
            "method": method,
            "params": params,
        }))
    }

    fn evaluate_session(
        next_id: &mut i64,
        sink: &mut impl CdpSink,
        session: &str,
        script: &str,
    ) -> Result<()> {
        Self::call_session(
            next_id,
            sink,
            session,
            "Runtime.evaluate",
            json!({"expression": script, "awaitPromise": false, "returnByValue": false}),
        )
    }
}

fn run(browser: &mut Browser, options: &Options) -> Result<()> {
    // Bounded like the GTK and servo backends' inbound queues. The two
    // readers — the compositor socket and the DevTools pipe — are both
    // producers, and the main loop can block writing a command to a browser
    // that is not reading, so an unbounded channel here grew with a flood
    // until the shell was killed for it.
    let (tx, rx) = mpsc::sync_channel::<Incoming>(DEFAULT_QUEUE_LIMIT);
    let guard_stale = Arc::new(AtomicBool::new(false));
    let devtools_drop_warned = Arc::new(AtomicBool::new(false));

    browser.read_into(
        tx.clone(),
        Arc::clone(&guard_stale),
        Arc::clone(&devtools_drop_warned),
    )?;
    let out = {
        let tx = tx.clone();
        viewport_shell_bridge::connect(&options.socket, move |line| {
            if !forward_compositor(&tx, line) {
                tracing::warn!("the shell's incoming queue is full; dropping a message");
            }
        })?
    };

    let mut session = ShellSession::new();
    session.start(browser)?;

    while let Ok(event) = rx.recv() {
        if guard_stale.swap(false, Ordering::AcqRel) {
            session.handle_stale_guard(browser)?;
        }
        match event {
            Incoming::Gone => {
                tracing::info!("the browser exited; stopping");
                return Ok(());
            }
            Incoming::Compositor(Line::Closed) => {
                tracing::info!("the compositor closed the socket; stopping");
                return Ok(());
            }
            Incoming::Compositor(Line::Event(json)) => {
                session.handle_compositor_event(browser, json)?;
            }
            Incoming::Cdp(message) => {
                session.handle_cdp(browser, &out, message)?;
            }
        }
    }
    Ok(())
}

fn take(next_id: &mut i64) -> i64 {
    let id = *next_id;
    *next_id += 1;
    id
}

/// The session id in a reply to `Target.attachToTarget`.
fn attached_session(message: &Value) -> Option<String> {
    message
        .get("result")?
        .get("sessionId")?
        .as_str()
        .map(str::to_owned)
}

/// The target id of a page, from `Target.targetCreated` or `Target.getTargets`.
fn page_target(message: &Value) -> Option<String> {
    let info = message.get("params")?.get("targetInfo")?;
    if info.get("type")?.as_str()? != "page" {
        return None;
    }
    info.get("targetId")?.as_str().map(str::to_owned)
}

/// The payload of a `Runtime.bindingCalled` for our binding, and the
/// execution context that called it.
///
/// The context is what lets the caller reject a subframe's call: the binding
/// exists in every context, and this function alone cannot tell where a call
/// came from.
fn binding_called(message: &Value) -> Option<(String, i64)> {
    if message.get("method")?.as_str()? != "Runtime.bindingCalled" {
        return None;
    }
    let params = message.get("params")?;
    if params.get("name")?.as_str()? != viewport_ipc::js::BINDING {
        return None;
    }
    let payload = params.get("payload")?.as_str()?.to_owned();
    let context = params.get("executionContextId")?.as_i64()?;
    Some((payload, context))
}

/// The browser process, and the pipe the protocol travels over.
struct Browser {
    child: Child,
    /// Commands out. The read half is the browser's fd 3.
    write: std::fs::File,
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
            write: std::fs::File::from(to_browser_write),
            read: Some(from_browser_read),
        })
    }

    /// Read the browser's half of the protocol on a thread of its own.
    fn read_into(
        &mut self,
        tx: mpsc::SyncSender<Incoming>,
        guard_stale: Arc<AtomicBool>,
        drop_warned: Arc<AtomicBool>,
    ) -> Result<()> {
        let read = self
            .read
            .take()
            .ok_or_else(|| anyhow!("the event pipe is already being read"))?;
        std::thread::Builder::new()
            .name("devtools".into())
            .spawn(move || {
                let mut file = std::fs::File::from(read);
                let mut pending = Vec::new();
                let mut buffer = [0u8; 16 * 1024];
                loop {
                    let read = match file.read(&mut buffer) {
                        Ok(0) => break,
                        Ok(n) => n,
                        Err(e) => {
                            tracing::error!("reading from the browser: {e}");
                            break;
                        }
                    };
                    pending.extend_from_slice(&buffer[..read]);
                    // Messages are NUL-terminated rather than newline
                    // delimited: the protocol carries JSON that may contain a
                    // newline inside a string, and does not escape it.
                    while let Some(end) = pending.iter().position(|byte| *byte == 0) {
                        let message: Vec<u8> = pending.drain(..=end).collect();
                        let message = &message[..message.len() - 1];
                        match serde_json::from_slice::<Value>(message) {
                            Ok(value) => match tx.try_send(Incoming::Cdp(value)) {
                                Ok(()) => {}
                                // The main loop is behind. Dropping here is
                                // what keeps this thread draining the
                                // browser's pipe, which is what lets a
                                // browser that is blocked writing finish and
                                // read commands again. Frame bookkeeping is
                                // the part that must not vanish unnoticed.
                                Err(mpsc::TrySendError::Full(message)) => {
                                    let Incoming::Cdp(value) = message else {
                                        // Only `Cdp` is sent here; another
                                        // variant in a full queue cannot
                                        // happen and has no policy to run.
                                        return;
                                    };
                                    if DocumentGuard::is_guard_critical(&value) {
                                        if !guard_stale.swap(true, Ordering::AcqRel) {
                                            tracing::warn!(
                                                "the shell's incoming queue is full; a frame \
                                                 update was dropped, waiting for a frame tree"
                                            );
                                        }
                                    } else if !drop_warned.swap(true, Ordering::Relaxed) {
                                        tracing::warn!(
                                            "the shell's incoming queue is full; dropping a \
                                             devtools message"
                                        );
                                    }
                                }
                                // The main loop has stopped; nothing is left
                                // to deliver to.
                                Err(mpsc::TrySendError::Disconnected(_)) => return,
                            },
                            Err(e) => tracing::warn!("undecodable devtools message: {e}"),
                        }
                    }
                }
                // The browser is gone. The main loop must hear it even if the
                // queue is full, so this one waits for a slot.
                let _ = tx.send(Incoming::Gone);
            })
            .context("starting the devtools reader")?;
        Ok(())
    }

    fn send(&mut self, message: &Value) -> Result<()> {
        let mut bytes = serde_json::to_vec(message).context("encoding a devtools command")?;
        bytes.push(0);
        // One owned File for the browser's life: every command writes through
        // it directly, so no fd is duplicated per command. Dropping it in
        // `stop()` closes the pipe — the EOF that asks the browser to exit.
        self.write
            .write_all(&bytes)
            .context("writing a devtools command")?;
        Ok(())
    }

    /// Ask the browser to go, then make sure it did.
    ///
    /// Closing the command pipe is how a browser started this way is asked to
    /// exit: it sees EOF on fd 3 and shuts down on its own, which is the
    /// graceful path. Killing it is what happens if it will not.
    fn stop(mut self) {
        // Both halves: the write end is the request, and the read end is held
        // here only when the reader thread never started.
        drop(self.write);
        drop(self.read);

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

    #[test]
    fn a_page_target_is_recognised_and_a_service_worker_is_not() {
        let page = json!({
            "method": "Target.targetCreated",
            "params": {"targetInfo": {"targetId": "abc", "type": "page"}},
        });
        assert_eq!(page_target(&page).as_deref(), Some("abc"));

        let worker = json!({
            "method": "Target.targetCreated",
            "params": {"targetInfo": {"targetId": "def", "type": "service_worker"}},
        });
        assert_eq!(page_target(&worker), None);
    }

    #[test]
    fn only_our_binding_is_treated_as_a_message() {
        let ours = json!({
            "method": "Runtime.bindingCalled",
            "params": {
                "name": viewport_ipc::js::BINDING,
                "payload": r#"{"type":"view.query"}"#,
                "executionContextId": 7,
            },
        });
        assert_eq!(
            binding_called(&ours).map(|(payload, _)| payload).as_deref(),
            Some(r#"{"type":"view.query"}"#)
        );

        // A page can add bindings of its own, and a compositor that forwarded
        // them would be taking instructions from whatever the page felt like
        // naming.
        let theirs = json!({
            "method": "Runtime.bindingCalled",
            "params": {"name": "somethingElse", "payload": "{}", "executionContextId": 7},
        });
        assert_eq!(binding_called(&theirs), None);
    }

    #[test]
    fn a_session_id_is_read_from_the_attach_reply() {
        let reply = json!({"id": 2, "result": {"sessionId": "S1"}});
        assert_eq!(attached_session(&reply).as_deref(), Some("S1"));
        assert_eq!(attached_session(&json!({"id": 2, "result": {}})), None);
    }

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

    /// A reload asked for before the page attached must not be discarded.
    #[test]
    fn a_reload_before_the_page_attaches_is_remembered() {
        let mut pending = false;
        assert_eq!(reload_target(None, &mut pending), None);
        assert!(pending, "the reload was consumed with nowhere to send it");
        assert_eq!(
            reload_target(Some("session"), &mut pending),
            Some("session"),
            "an attached page takes the reload directly"
        );
    }

    #[derive(Default)]
    struct MockCdp {
        sent: Vec<Value>,
    }

    impl CdpSink for MockCdp {
        fn send(&mut self, message: &Value) -> Result<()> {
            self.sent.push(message.clone());
            Ok(())
        }
    }

    impl MockCdp {
        fn methods(&self) -> Vec<&str> {
            self.sent
                .iter()
                .filter_map(|msg| msg.get("method").and_then(Value::as_str))
                .collect()
        }

        fn evaluated_expressions(&self) -> Vec<&str> {
            self.sent
                .iter()
                .filter(|msg| msg.get("method").and_then(Value::as_str) == Some("Runtime.evaluate"))
                .filter_map(|msg| msg.pointer("/params/expression").and_then(Value::as_str))
                .collect()
        }
    }

    #[derive(Default)]
    struct MockOutbound {
        sent: std::cell::RefCell<Vec<String>>,
    }

    impl OutboundSink for MockOutbound {
        fn send(&self, json: String) {
            self.sent.borrow_mut().push(json);
        }
    }

    fn frame_tree_msg(url: &str) -> Value {
        json!({"result": {"frameTree": {"frame": {"id": "main", "url": url}}}})
    }

    fn main_context_msg(id: i64) -> Value {
        json!({
            "method": "Runtime.executionContextCreated",
            "params": {"context": {"id": id, "auxData": {"isDefault": true, "frameId": "main"}}},
        })
    }

    #[test]
    fn session_attaches_once_and_drains_queued_events_on_load() {
        let mut cdp = MockCdp::default();
        let out = MockOutbound::default();
        let mut session = ShellSession::new();

        session.start(&mut cdp).expect("start");
        assert_eq!(cdp.methods(), ["Target.setDiscoverTargets"]);

        // Queue a compositor event before attach.
        session
            .handle_compositor_event(&mut cdp, r#"{"type":"view.added","id":1}"#.into())
            .expect("queue before attach");
        assert_eq!(session.queued.len(), 1);

        // Duplicate target announcements only attach once.
        let target = json!({
            "method": "Target.targetCreated",
            "params": {"targetInfo": {"targetId": "T1", "type": "page"}},
        });
        session
            .handle_cdp(&mut cdp, &out, target.clone())
            .expect("first target");
        session
            .handle_cdp(&mut cdp, &out, target)
            .expect("duplicate target ignored");
        assert_eq!(
            cdp.methods()
                .into_iter()
                .filter(|m| *m == "Target.attachToTarget")
                .count(),
            1
        );

        cdp.sent.clear();
        session
            .handle_cdp(&mut cdp, &out, json!({"result": {"sessionId": "S1"}}))
            .expect("attach reply");
        assert_eq!(
            cdp.methods(),
            [
                "Page.enable",
                "Page.getFrameTree",
                "Runtime.enable",
                "Runtime.addBinding",
                "Page.addScriptToEvaluateOnNewDocument",
                "Runtime.evaluate",
            ]
        );
        assert!(!session.ready);
        assert_eq!(session.queued.len(), 1);

        // Frame bookkeeping names the URL and context, but does not drain yet.
        cdp.sent.clear();
        session
            .handle_cdp(&mut cdp, &out, frame_tree_msg("file:///shell/index.html"))
            .expect("frame tree");
        session
            .handle_cdp(&mut cdp, &out, main_context_msg(7))
            .expect("context");
        assert!(cdp.sent.is_empty());
        assert_eq!(session.queued.len(), 1);

        // Load event opens the gate and drains queued events.
        session
            .handle_cdp(&mut cdp, &out, json!({"method": "Page.loadEventFired"}))
            .expect("load");
        assert!(session.ready);
        assert!(session.queued.is_empty());
        assert_eq!(
            cdp.evaluated_expressions(),
            [viewport_ipc::js::dispatch(
                r#"{"type":"view.added","id":1}"#
            )]
        );

        // Subsequent events evaluate directly, and valid bindings forward out.
        cdp.sent.clear();
        session
            .handle_compositor_event(&mut cdp, r#"{"type":"view.removed","id":1}"#.into())
            .expect("direct dispatch");
        assert_eq!(
            cdp.evaluated_expressions(),
            [viewport_ipc::js::dispatch(
                r#"{"type":"view.removed","id":1}"#
            )]
        );

        session
            .handle_cdp(
                &mut cdp,
                &out,
                json!({
                    "method": "Runtime.bindingCalled",
                    "params": {
                        "name": viewport_ipc::js::BINDING,
                        "payload": r#"{"type":"view.query"}"#,
                        "executionContextId": 7,
                    },
                }),
            )
            .expect("binding");
        assert_eq!(out.sent.borrow().as_slice(), [r#"{"type":"view.query"}"#]);
    }

    #[test]
    fn session_replays_pending_reload_on_attach_and_holds_events_until_load() {
        let mut cdp = MockCdp::default();
        let out = MockOutbound::default();
        let mut session = ShellSession::new();

        session
            .handle_compositor_event(&mut cdp, r#"{"type":"shell.reload"}"#.into())
            .expect("pre-attach reload");
        session
            .handle_compositor_event(&mut cdp, r#"{"type":"config"}"#.into())
            .expect("pre-attach event");
        assert!(session.pending_reload);
        assert_eq!(session.queued.len(), 1);

        session
            .handle_cdp(&mut cdp, &out, json!({"result": {"sessionId": "S1"}}))
            .expect("attach");
        assert!(!session.pending_reload);
        assert!(!session.ready);
        assert_eq!(cdp.methods().last().copied(), Some("Page.reload"));
        assert_eq!(session.queued.len(), 1);

        // Once the reloaded document commits and loads, queued events drain.
        cdp.sent.clear();
        session
            .handle_cdp(&mut cdp, &out, frame_tree_msg("file:///shell/index.html"))
            .expect("frame tree");
        session
            .handle_cdp(&mut cdp, &out, main_context_msg(1))
            .expect("context");
        session
            .handle_cdp(&mut cdp, &out, json!({"method": "Page.loadEventFired"}))
            .expect("load");
        assert!(session.ready);
        assert_eq!(
            cdp.evaluated_expressions(),
            [viewport_ipc::js::dispatch(r#"{"type":"config"}"#)]
        );

        // A live reload closes the gate again until the next load event.
        cdp.sent.clear();
        session
            .handle_compositor_event(&mut cdp, r#"{"type":"shell.reload"}"#.into())
            .expect("live reload");
        assert!(!session.ready);
        assert_eq!(cdp.methods(), ["Page.reload"]);

        cdp.sent.clear();
        session
            .handle_compositor_event(&mut cdp, r#"{"type":"output.layout"}"#.into())
            .expect("event during reload");
        assert!(cdp.sent.is_empty());
        assert_eq!(session.queued.len(), 1);

        session
            .handle_cdp(&mut cdp, &out, json!({"method": "Page.loadEventFired"}))
            .expect("reloaded");
        assert!(session.ready);
        assert_eq!(
            cdp.evaluated_expressions(),
            [viewport_ipc::js::dispatch(r#"{"type":"output.layout"}"#)]
        );
    }

    #[test]
    fn stale_guard_holds_events_until_fresh_frame_tree_arrives() {
        let mut cdp = MockCdp::default();
        let out = MockOutbound::default();
        let mut session = ShellSession::new();

        session
            .handle_cdp(&mut cdp, &out, json!({"result": {"sessionId": "S1"}}))
            .expect("attach");
        session
            .handle_cdp(&mut cdp, &out, frame_tree_msg("file:///shell/index.html"))
            .expect("frame tree");
        session
            .handle_cdp(&mut cdp, &out, main_context_msg(1))
            .expect("context");
        session
            .handle_cdp(&mut cdp, &out, json!({"method": "Page.loadEventFired"}))
            .expect("load");
        assert!(session.ready);

        cdp.sent.clear();
        session.handle_stale_guard(&mut cdp).expect("stale guard");
        assert!(!session.ready);
        assert!(session.waiting_for_url);
        assert_eq!(session.doc.guard.main_url, None);
        assert_eq!(cdp.methods(), ["Page.getFrameTree"]);

        // Events wait instead of evaluating while waiting for a fresh frame tree.
        cdp.sent.clear();
        session
            .handle_compositor_event(&mut cdp, r#"{"type":"view.focused","id":3}"#.into())
            .expect("queued while stale");
        assert!(cdp.sent.is_empty());
        assert_eq!(session.queued.len(), 1);

        // Fresh frame tree naming an allowed URL re-opens without a new load event.
        session
            .handle_cdp(&mut cdp, &out, frame_tree_msg("file:///shell/index.html"))
            .expect("fresh frame tree");
        assert!(!session.waiting_for_url);
        assert!(session.ready);
        assert!(session.queued.is_empty());
        assert_eq!(
            cdp.evaluated_expressions(),
            [viewport_ipc::js::dispatch(
                r#"{"type":"view.focused","id":3}"#
            )]
        );
    }

    #[test]
    fn disallowed_origin_drops_events_and_clears_queue_on_load() {
        let mut cdp = MockCdp::default();
        let out = MockOutbound::default();
        let mut session = ShellSession::new();

        session
            .handle_compositor_event(&mut cdp, r#"{"type":"queued.before.nav"}"#.into())
            .expect("queued");
        session
            .handle_cdp(&mut cdp, &out, json!({"result": {"sessionId": "S1"}}))
            .expect("attach");
        cdp.sent.clear();

        // Main frame navigates to a disallowed remote origin.
        session
            .handle_cdp(
                &mut cdp,
                &out,
                json!({
                    "method": "Page.frameNavigated",
                    "params": {"frame": {"id": "main", "url": "https://example.com/"}},
                }),
            )
            .expect("navigated away");
        session
            .handle_cdp(&mut cdp, &out, main_context_msg(2))
            .expect("remote context");

        // New compositor events are dropped at the door and warned once.
        session
            .handle_compositor_event(&mut cdp, r#"{"type":"secret.clipboard"}"#.into())
            .expect("dropped");
        assert!(session.warned_drop);
        assert_eq!(session.queued.len(), 1);

        // Load event on disallowed origin clears queued events instead of draining.
        session
            .handle_cdp(&mut cdp, &out, json!({"method": "Page.loadEventFired"}))
            .expect("load remote");
        assert!(!session.ready);
        assert!(session.queued.is_empty());
        assert!(cdp.sent.is_empty());

        // Binding call from disallowed origin is also dropped.
        session
            .handle_cdp(
                &mut cdp,
                &out,
                json!({
                    "method": "Runtime.bindingCalled",
                    "params": {
                        "name": viewport_ipc::js::BINDING,
                        "payload": r#"{"type":"view.close"}"#,
                        "executionContextId": 2,
                    },
                }),
            )
            .expect("binding blocked");
        assert!(out.sent.borrow().is_empty());
    }

    #[test]
    fn allowed_url_before_attach_preserves_queued_events_until_load() {
        let mut cdp = MockCdp::default();
        let out = MockOutbound::default();
        let mut session = ShellSession::new();

        session
            .handle_compositor_event(&mut cdp, r#"{"type":"view.added","id":1}"#.into())
            .expect("queued before attach");
        assert_eq!(session.queued.len(), 1);

        // Allowed main-frame URL is already known before attach completes.
        session
            .handle_cdp(
                &mut cdp,
                &out,
                json!({
                    "method": "Page.frameNavigated",
                    "params": {"frame": {"id": "main", "url": "file:///shell/index.html"}},
                }),
            )
            .expect("allowed navigation");

        session
            .handle_cdp(&mut cdp, &out, json!({"result": {"sessionId": "S1"}}))
            .expect("attach");
        assert!(!session.ready);
        assert_eq!(session.queued.len(), 1);

        cdp.sent.clear();
        session
            .handle_cdp(&mut cdp, &out, json!({"method": "Page.loadEventFired"}))
            .expect("load");
        assert!(session.ready);
        assert!(session.queued.is_empty());
        assert_eq!(
            cdp.evaluated_expressions(),
            [viewport_ipc::js::dispatch(
                r#"{"type":"view.added","id":1}"#
            )]
        );
    }
}
