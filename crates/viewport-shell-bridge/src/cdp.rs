// SPDX-License-Identifier: MIT
//
// Engine-neutral DevTools (CDP) session state machine and wire helpers shared
// by Chromium-family shell processes.

use std::collections::VecDeque;

use anyhow::Result;
use serde_json::{json, Value};

use crate::{DocumentGuard, EventQueue};

/// The most in-flight DevTools commands whose method is remembered.
///
/// Replies arrive in order on one pipe, so only the newest handful of commands
/// can be unanswered; the cap exists so a browser that stops answering cannot
/// grow the record without bound. A refusal whose id has aged out is still
/// reported, only without a method to name.
const MAX_UNANSWERED: usize = 64;

/// What a refusal is called when its id names no command this session has
/// sent — the browser answered something nobody asked for, or the id aged out
/// of [`Commands::unanswered`].
const UNATTRIBUTED: &str = "an unknown command";

/// The DevTools commands sent and not yet answered.
///
/// A refusal arrives as `{"id": n, "error": {...}}`: the browser echoes the id
/// and nothing else, so the id is the only handle on which command failed.
/// Remembering the method beside the id is what lets the log name it instead
/// of printing a bare error.
struct Commands {
    next_id: i64,
    unanswered: VecDeque<(i64, &'static str)>,
}

impl Commands {
    fn new() -> Self {
        Self {
            next_id: 1,
            unanswered: VecDeque::new(),
        }
    }

    /// Allocate the id for a command and remember what it was.
    fn take(&mut self, method: &'static str) -> i64 {
        let id = self.next_id;
        self.next_id += 1;
        self.unanswered.push_back((id, method));
        if self.unanswered.len() > MAX_UNANSWERED {
            self.unanswered.pop_front();
        }
        id
    }

    /// Forget a command that has been answered — with a result or a refusal
    /// alike — and return its method. A command is answered once, so the id
    /// does not stay in the record.
    fn answered(&mut self, id: i64) -> Option<&'static str> {
        let index = self.unanswered.iter().position(|(sent, _)| *sent == id)?;
        self.unanswered.remove(index).map(|(_, method)| method)
    }
}

/// Remember a reload that arrived before a target session attached.
pub fn reload_target<'a>(session: Option<&'a str>, pending: &mut bool) -> Option<&'a str> {
    match session {
        Some(session) => Some(session),
        None => {
            *pending = true;
            None
        }
    }
}

/// DevTools command sink driven by [`CdpSession`].
pub trait CdpSink {
    fn send(&mut self, message: &Value) -> Result<()>;
}

/// How many `Target.getTargets` requests may go unanswered before the
/// session stops asking, after a detach that named no target.
///
/// The ask is what recovers that detach: Chromium does not re-announce a
/// page that already exists, so waiting for `Target.targetCreated` alone
/// wedges the shell. Retrying is bounded for the same reason the attach is:
/// a browser that never answers cannot turn the waiting into a loop.
const GET_TARGETS_ATTEMPTS: u32 = 4;

/// How many `Target.attachToTarget` requests may go unanswered before the
/// session stops asking.
///
/// The attach is what installs the bridge and nothing else asks for it: a
/// request that errors, or whose reply is lost, is the shell permanently
/// unattached with a queue that only sheds. Retrying is bounded so a browser
/// that refuses the attach cannot turn the refusal itself into a loop — the
/// count starts over when a page is announced again, which is a fresh
/// opportunity rather than another answer to the same request.
const ATTACH_ATTEMPTS: u32 = 4;

/// A `Target.attachToTarget` that has been sent and not answered.
///
/// Its id is what the answer is matched against. A reply carrying it installs
/// the bridge; an `error` carrying it is the browser refusing the attach, and
/// is the one difference between a session that may ask again and one that
/// waits for ever.
struct Attach {
    /// The request id the reply will name.
    id: i64,
    /// The page the request names, so a retry asks for the same page.
    target: String,
    /// Requests sent for this page so far, the first one included.
    attempts: u32,
}

/// A `Target.getTargets` that has been sent and not answered.
///
/// Its id is what the reply is matched against. The browser is asked for its
/// targets only when a detach names none, because a page that already exists
/// is not announced again; the reply's first page is attached afresh, exactly
/// as a freshly announced one is.
struct GetTargets {
    /// The request id the reply will name.
    id: i64,
    /// Requests sent so far, the first one included.
    attempts: u32,
}

/// Page-to-compositor sink driven by [`CdpSession`].
pub trait OutboundSink {
    fn send(&self, json: String);
}

impl OutboundSink for crate::Sender {
    fn send(&self, json: String) {
        crate::Sender::send(self, json);
    }
}

/// What losing a DevTools message costs, as the recovery obligations it
/// leaves behind.
///
/// The transport drops a message when its channel to the main loop is full —
/// it has to keep draining the browser's pipe, or a browser blocked writing
/// stops reading commands. Most of what a page sends is replaceable: another
/// console line, another binding call, another subframe navigation. A handful
/// of messages are not, and dropping one of them silently is what wedges the
/// shell: nothing else asks for it, so the state it moves stays where it was
/// for the life of the session.
///
/// Each bit is one such state and the way back from losing it. The bits are a
/// set because one dropped message can leave more than one obligation, and
/// because several can be dropped before the main loop gets to look.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Loss(u8);

impl Loss {
    /// Nothing was lost that the browser will not say again.
    pub const NOTHING: Self = Self(0);
    /// Frame bookkeeping: the frame tree, a top-frame navigation, or the
    /// clearing of the execution contexts. Events are held until a fresh
    /// `Page.getFrameTree` names the document again.
    pub const FRAME_STATE: Self = Self(1);
    /// `Page.loadEventFired`: the one event that opens the load gate. Only the
    /// page's own `document.readyState` can say whether that document loaded,
    /// so the loss is answered with a probe — and a reload when it turns out
    /// the load event was the only announcement left.
    pub const LOAD_EVENT: Self = Self(2);
    /// `Runtime.executionContextCreated`: the context the bridge speaks
    /// through. `Runtime.enable` reports every context that exists, which is
    /// the only way to ask for the announcement again.
    pub const CONTEXT: Self = Self(4);
    /// `Target.detachedFromTarget`: the page session this machine was
    /// attached to is gone, and every command to it will be refused. The
    /// browser still holds the page; it has to be attached afresh.
    pub const DETACH: Self = Self(8);
    /// `Target.targetCreated` for a page: the announcement that asks for the
    /// first attach. Chromium does not announce a page that already exists,
    /// so the loss is answered by asking the browser what it holds.
    pub const PAGE_ANNOUNCEMENT: Self = Self(16);
    /// A reply. Only one of them is worth asking for again — see
    /// [`CdpSession::handle_dropped_reply`].
    pub const REPLY: Self = Self(32);

    /// The empty set, for a reader that has nothing to report.
    pub const fn none() -> Self {
        Self::NOTHING
    }

    /// Whether nothing irreplaceable was lost.
    pub const fn is_nothing(self) -> bool {
        self.0 == 0
    }

    /// Whether every obligation in `other` is in this set.
    pub const fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }

    /// This set and `other`, for two losses reported before the loop looked.
    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    /// The set as the bits the transport's flag carries.
    pub const fn bits(self) -> u8 {
        self.0
    }

    /// The set a transport's flag holds.
    pub const fn from_bits(bits: u8) -> Self {
        Self(bits)
    }
}

/// What dropping `message` costs, if anything.
///
/// [`DocumentGuard::is_guard_critical`] is the document-state half of this —
/// the messages that move the frame the origin policy is checked against.
/// The rest are the lifecycle messages whose loss is just as permanent: the
/// load event nothing repeats, the execution context announcement that names
/// the context the bridge speaks through, and the two target messages that
/// are the only way into a page session. Everything else a page can flood is
/// checked against the guard when it is delivered, so dropping it cannot grant
/// anything.
pub fn loss_of(message: &Value) -> Loss {
    match message.get("method").and_then(Value::as_str) {
        Some("Page.loadEventFired") => return Loss::LOAD_EVENT,
        Some("Runtime.executionContextCreated") => return Loss::CONTEXT,
        Some("Target.detachedFromTarget") => return Loss::DETACH,
        // A non-page target — a service worker, an iframe target — is not
        // something the shell attaches to, and Chromium announces those
        // repeatedly. Only the page announcement is the way into the desktop.
        Some("Target.targetCreated") => {
            return if page_target(message).is_some() {
                Loss::PAGE_ANNOUNCEMENT
            } else {
                Loss::NOTHING
            };
        }
        _ => {}
    }
    if DocumentGuard::is_guard_critical(message) {
        return Loss::FRAME_STATE;
    }
    if is_reply(message) {
        return Loss::REPLY;
    }
    Loss::NOTHING
}

/// State machine for one DevTools-driven shell session.
///
/// Tracks target attachment, document origin/load gating, pre-load event
/// queueing, deferred reloads, and stale-guard recovery without touching the
/// process transport directly.
pub struct CdpSession {
    /// Origin and load gate for the current shell document. The load half of
    /// `ready` is tracked by the gate inside, so no bookkeeping message can
    /// open it: see `LoadGate` for the race this closes.
    doc: DocumentGuard,
    /// One line per session when a compositor event is refused, not one per
    /// event: a subframe that keeps trying must not become the log.
    ///
    /// Kept apart from `warned_page_drop`: the two warnings report opposite
    /// directions of loss. Sharing one flag let a single refused iframe
    /// binding call — a page's own chatter — silence the warning that the
    /// desktop's events are being thrown away.
    warned_event_drop: bool,
    /// One line per session when a page-to-compositor message is refused.
    warned_page_drop: bool,
    /// Attached CDP page session id, once `Target.attachToTarget` succeeds.
    session: Option<String>,
    /// The attach that has been sent and not answered, if any. Set for as long
    /// as a request is outstanding, so a page target announced twice is not
    /// attached twice — and cleared by the reply, by a refusal, and by the
    /// transport ending, so it can never outlive the request it describes.
    attach: Option<Attach>,
    /// The `Target.getTargets` recovery ask that has been sent and not
    /// answered, if any. Set only between a detach that named no target and
    /// the reply to that ask, so a page announced in the meantime (or an
    /// ordinary `targetCreated`) attaches once, not twice.
    get_targets: Option<GetTargets>,
    /// Set when the bounded attach has been spent and nothing will ask again.
    ///
    /// Two roads lead here and they are the same dead end: `attach_again`
    /// spent the last of [`ATTACH_ATTEMPTS`] (every refusal, or every dropped
    /// reply, answered the same way), and an `install_bridge` whose write
    /// failed after the reply was taken — the session id was spent on a
    /// half-installed bridge and keeping it would evaluate the desktop into
    /// a page with no binding. Clearing `attach` alone said nothing: the
    /// announcements that restart the count may never come, so the shell
    /// waited for ever while the queue shed past its bound. Drivers read
    /// [`CdpSession::attach_exhausted`] and arm their recovery deadline on
    /// it; cleared by a successful install, by a fresh attach, and by
    /// `handle_disconnect` — a new transport is a new budget, not another
    /// answer to the spent one.
    exhausted: bool,
    /// The `document.readyState` probe sent at the end of
    /// [`CdpSession::install_bridge`], until it is answered.
    ///
    /// The probe is how a page that had already run its own scripts when the
    /// bridge was installed is told apart from one that will still deliver
    /// `Page.loadEventFired`. A page that finishes loading before the attach
    /// — a fast `file://` document racing `Page.enable`, or a live page
    /// re-attached after `Target.detachedFromTarget` — never delivers that
    /// event again, and the shim reached it after `data/shell/state.js` had
    /// already read `window.webkit?.messageHandlers?.viewport` away. The
    /// answer is a reload: the replacement document gets the shim from
    /// `Page.addScriptToEvaluateOnNewDocument` before any of its own scripts
    /// run, and its load event is the one that opens the gate.
    ready_probe: Option<i64>,
    /// Whether compositor events can be evaluated directly into the page.
    ready: bool,
    /// Compositor events waiting until the shell document is attached and loaded.
    queued: EventQueue,
    /// A reload that arrived before there was a session to send it to.
    pending_reload: bool,
    /// Set when a DevTools frame message was dropped: events wait until a
    /// fresh frame tree names the document again.
    waiting_for_url: bool,
    /// Ids and methods of the commands the browser has not answered, so a
    /// refusal can name the command it belongs to.
    commands: Commands,
    /// The DevTools methods whose refusals have already been logged.
    ///
    /// One line per method is the rate limit: a command that fails on every
    /// compositor event would otherwise log once per event, and the flood of
    /// lines is what hides the failure. It is deliberately not cleared by
    /// [`CdpSession::handle_disconnect`] — a shell that reconnects into the
    /// same failure must not become the log either.
    refused: Vec<&'static str>,
}

impl Default for CdpSession {
    fn default() -> Self {
        Self::new()
    }
}

impl CdpSession {
    pub fn new() -> Self {
        Self {
            doc: DocumentGuard::default(),
            warned_event_drop: false,
            warned_page_drop: false,
            session: None,
            attach: None,
            get_targets: None,
            exhausted: false,
            ready_probe: None,
            ready: false,
            queued: EventQueue::with_default_limit(),
            pending_reload: false,
            waiting_for_url: false,
            commands: Commands::new(),
            refused: Vec::new(),
        }
    }

    /// Ask the browser to announce target creation events.
    pub fn start(&mut self, sink: &mut impl CdpSink) -> Result<()> {
        Self::call_target(
            &mut self.commands,
            sink,
            "Target.setDiscoverTargets",
            json!({"discover": true}),
        )
    }

    /// Whether compositor events are being evaluated into a loaded page.
    pub fn is_ready(&self) -> bool {
        self.ready
    }

    /// Whether the bounded attach is spent and nothing will ask again.
    ///
    /// Set when [`ATTACH_ATTEMPTS`] attach requests have been refused or
    /// their replies dropped, and when an `install_bridge` failed after the
    /// attach reply was taken. It is the one state the shell can sit in
    /// for ever otherwise: the attach that installs the bridge is asked
    /// for only by a page announcement, and a browser that has stopped
    /// announcing pages — or never announced one this transport — gives
    /// no further signal while the queue sheds past its bound. Drivers
    /// arm their recovery deadline on this and exit for a fresh shell
    /// process, whose compositor connection is its own.
    ///
    /// Cleared by a successful install, by a fresh attach, and by
    /// [`CdpSession::handle_disconnect`]: a new page announcement is a
    /// fresh budget, and a new transport is a fresh browser to ask.
    pub fn attach_exhausted(&self) -> bool {
        self.exhausted
    }

    /// How many queued compositor events have been shed past the bound
    /// since the last drain reported them.
    ///
    /// The count is normally spoken once, when a page finally loads and
    /// takes what is left. A shell whose attach was exhausted may never
    /// load, and its deadline exit is the last moment the loss can be
    /// said — so the driver reads the count there without consuming it.
    pub fn queued_dropped(&self) -> usize {
        self.queued.dropped()
    }

    /// Forget a transport that has ended, keeping the events that were waiting
    /// on it.
    ///
    /// A DevTools pipe that drops takes the session id, the attachment, the
    /// frame tree and the known URL with it: they all name a document that
    /// went away with the browser. What must *not* go with it is the queue —
    /// events keep arriving from the compositor while there is no page to
    /// evaluate them into, and this puts the session back in the state a
    /// startup is in, so they wait there instead of being dropped or evaluated
    /// into a context that no longer exists. Nothing new is needed to replay
    /// them: the next attach installs the bridge again, a fresh frame tree
    /// names the document, and its load event drains the queue through the
    /// path that already exists.
    ///
    /// The load gate is shut for the same reason it is shut across a reload: a
    /// new browser is a new document even at the same URL, and its scripts
    /// have not run until its load event says they have. `ready` is false from
    /// here until then.
    pub fn handle_disconnect(&mut self) {
        self.session = None;
        // The request went with the pipe that was carrying it; a browser that
        // comes back is asked again from `Target.targetCreated`.
        self.attach = None;
        self.get_targets = None;
        // The readiness probe named a document that went with the session, so
        // its answer can no longer open or reload anything.
        self.ready_probe = None;
        // …and so did the spent budget: the next browser is asked afresh,
        // and an exhaustion carried across it would hand an exiting shell
        // to a page that had not refused anything yet.
        self.exhausted = false;
        self.ready = false;
        self.waiting_for_url = true;
        self.doc.guard.forget_url();
        self.doc.gate.reload_requested();
    }

    /// The page session ended while the browser did not: the target it was
    /// attached to went away underneath it (a renderer crash, a closed tab, a
    /// session the browser took back), and the browser reports that as
    /// `Target.detachedFromTarget` rather than by ending the pipe.
    ///
    /// What is lost is the same as across a dropped transport — the session
    /// id, the frame tree and the known URL all name a document that is gone —
    /// and so is what has to be kept: the queue, and the closed gates, so
    /// events wait for a page instead of being evaluated into the one the
    /// browser already forgot. Every such evaluate was refused, and each
    /// refusal was logged; a detached page therefore turned into a warning
    /// per compositor event against a session that no longer existed.
    ///
    /// The difference from a dropped transport is that the browser is still
    /// here, so nothing is restarted. The event names the target that was
    /// detached and that target is attached afresh — the reply installs the
    /// bridge into the page exactly as it did the first time, and the next
    /// load event drains the queue. Discovery is deliberately not re-enabled
    /// instead: `Target.setDiscoverTargets` announces the targets that already
    /// exist when a browser first enables it, and re-enabling it in a browser
    /// that is already running announces only targets created since (measured
    /// against Chromium 158), so a page that stayed alive would never be
    /// announced again. A target that is gone with the document makes the
    /// attach fail, which leaves this in the state a startup is in — waiting
    /// for a page target to be announced.
    ///
    /// A detach that names no target is asked about instead: `Target.getTargets`
    /// lists the targets the browser still holds, and the first page among
    /// them is the one to attach afresh. Waiting for a future
    /// `Target.targetCreated` alone would wedge the shell, because Chromium
    /// does not re-announce a page that already exists.
    pub fn handle_detach(&mut self, sink: &mut impl CdpSink, target: Option<&str>) -> Result<()> {
        self.handle_disconnect();
        match target {
            // A fresh request, with the attempt count starting over: the page
            // that was announced once and detached is a new opportunity, not
            // another answer to the request the browser just took back.
            Some(target) => self.attach_to(sink, target, 1),
            None => self.ask_for_targets(sink, 1),
        }
    }

    /// Fail closed after a guard-critical DevTools message was dropped under
    /// load: forget the URL, hold events, and ask for a fresh frame tree.
    pub fn handle_stale_guard(&mut self, sink: &mut impl CdpSink) -> Result<()> {
        self.doc.guard.forget_url();
        self.ready = false;
        self.waiting_for_url = true;
        tracing::warn!("the shell's frame state is stale; waiting for a fresh frame tree");
        if let Some(session) = self.session.as_deref() {
            Self::call_session(
                &mut self.commands,
                sink,
                session,
                "Page.getFrameTree",
                json!({}),
            )?;
        }
        Ok(())
    }

    /// Forward or queue one compositor event JSON line for the shell document.
    ///
    /// The reload is recognised first, ahead of the origin gate. That gate
    /// exists to keep the desktop's own events out of a document that navigated
    /// away; a reload carries none of them. It is an instruction from the
    /// compositor, matched on the top-level `type` alone (`crate::is_reload`),
    /// and the compositor sends it exactly once — so refusing it because the
    /// document is on an error page (whose origin is never the shell's) leaves
    /// the shell stranded there with no way back.
    pub fn handle_compositor_event(&mut self, sink: &mut impl CdpSink, json: String) -> Result<()> {
        if crate::is_reload(&json) {
            tracing::info!("reloading the shell");
            return self.trigger_reload(sink);
        }
        if !self.doc.guard.events_allowed() {
            if !self.warned_event_drop {
                self.warned_event_drop = true;
                tracing::warn!(
                    "dropping a compositor event: the shell left the allowed \
                     origin; set {}=1 to allow a remote shell",
                    viewport_ipc::js::ALLOW_REMOTE_SHELL_ENV
                );
            }
            return Ok(());
        }
        if self.waiting_for_url {
            self.queued.push(json);
            return Ok(());
        }
        match (self.ready, self.session.as_deref()) {
            (true, Some(session)) => {
                match Self::evaluate_session(
                    &mut self.commands,
                    sink,
                    session,
                    &viewport_ipc::js::dispatch(&json),
                ) {
                    Ok(()) => Ok(()),
                    Err(error) => {
                        // The sink refused this event because the session went
                        // away underneath it. The disconnect state is the one
                        // that holds the queue and shuts `ready`, so routing the
                        // failure there keeps the event instead of propagating
                        // an error whose caller exits the process and loses it
                        // — the direct-dispatch twin of the drain case in
                        // `sync_ready_and_drain`.
                        tracing::warn!(
                            "the browser refused an evaluate ({error:#}); holding the \
                             compositor event until a fresh page loads"
                        );
                        self.queued.push(json);
                        self.handle_disconnect();
                        Ok(())
                    }
                }
            }
            _ => {
                self.queued.push(json);
                Ok(())
            }
        }
    }

    /// Process one decoded CDP message from the browser.
    pub fn handle_cdp(
        &mut self,
        sink: &mut impl CdpSink,
        out: &impl OutboundSink,
        message: Value,
    ) -> Result<()> {
        // Before anything else: a detach names a session, and a session that
        // has been detached is one the browser will refuse every command to.
        // Matching it against the one this machine is attached to keeps the
        // detach of any other target from taking the live page down.
        if let Some((detached, target)) = detached_session(&message) {
            if self.session.as_deref() == Some(detached) {
                tracing::warn!(
                    "the page session was detached; re-attaching it and holding events until it loads"
                );
                self.handle_detach(sink, target)?;
            }
            return Ok(());
        }

        // A reply answers a command, whatever it says: its id leaves the
        // in-flight record here so the record only holds commands the browser
        // has not answered. A refusal reads its method back from that record a
        // few lines down, which is the only way the error payload — which is
        // nothing but `{"id": n, "error": {...}}` — can name its command.
        let answered_id = message.get("id").and_then(Value::as_i64);

        // Everything tagged with a session belongs to that session, and only
        // the one this machine is attached to may move its bookkeeping. A
        // flattened browser carries other sessions too — the page can attach
        // its own, and a session that was detached leaves messages in flight
        // — and an event from any of them that reached `FrameGuard` would
        // rewrite the shell's frame or revoke its bridge. Message ids are per
        // session, so a foreign reply with an id that collides with one of
        // ours must not consume ours either: this runs before the record is
        // read. The detach above is handled first because the browser sends it
        // on the root session, without a top-level id.
        if let Some(session) = message.get("sessionId").and_then(Value::as_str) {
            if self.session.as_deref() != Some(session) {
                return Ok(());
            }
        }

        let answered = answered_id.and_then(|id| self.commands.answered(id));

        // The answer to the readiness probe `install_bridge` ends with. A page
        // that had already run its own scripts when the bridge was installed
        // will not deliver `Page.loadEventFired` again, so nothing else would
        // ever open the gate; the reload is what produces a document the shim
        // was in place for.
        //
        // A gate that is already open needs nothing: the probe is also asked
        // again after a lost load event or a re-announced execution context,
        // and a document that is loaded and admitted must not be reloaded just
        // because it is loaded.
        if answered_id.is_some() && answered_id == self.ready_probe {
            self.ready_probe = None;
            if !self.ready && ready_state_missed_bridge(&message) {
                tracing::info!(
                    "the page had already loaded before the bridge was installed; reloading it"
                );
                self.trigger_reload(sink)?;
            }
            return Ok(());
        }

        if let Some(id) = attached_session(&message) {
            // Answered, however late: a reply carries the session id of the
            // request it answers, and no request of ours is outstanding once
            // one has been answered.
            self.attach = None;
            if self.session.is_some() {
                // A retried attach answered after the one before it already
                // was. The bridge lives in the session that came first;
                // installing it again would be a second `addBinding` and a
                // second shim for the same document. The duplicate is let
                // go again instead: a `Target.attachToTarget` is a session
                // in the browser, and one a retry left behind after its
                // reply was dropped is attached there for the process's
                // life — holding a copy of the page with the bridge
                // installed, and answering nothing.
                Self::call_target(
                    &mut self.commands,
                    sink,
                    "Target.detachFromTarget",
                    json!({"sessionId": id}),
                )?;
                return Ok(());
            }
            tracing::info!("attached to the page");
            // The session id is stored only once the bridge is in: a write
            // that fails part-way through `install_bridge` spends the id on
            // a half-installed page, and keeping it would evaluate the
            // desktop into a document with no binding. The error reaches the
            // caller, and a `CdpSink` that refuses a write is a pipe that has
            // ended: the driver treats it as the transport going away — which
            // restarts the browser and asks for the page again — rather than
            // as an answer this session has to wait out.
            self.install_bridge(sink, &id)?;
            self.exhausted = false;
            self.session = Some(id);
            if self.pending_reload {
                self.trigger_reload(sink)?;
            } else {
                self.sync_ready_and_drain(sink, true)?;
            }
            return Ok(());
        }

        if let Some(target) = page_target(&message) {
            // One request outstanding at a time: the announcement of a page is
            // what asks for the attach, and it is repeated as the target's URL
            // settles. `attach_to` allocates the id through `commands`, so the
            // request is in the record a refusal can name it from.
            //
            // A `getTargets` reply that names a page is the same announcement
            // by another route — the recovery ask after a detach that named
            // no target — so it attaches here too, and clears the ask it
            // answered. A reply naming no page (or no ask outstanding) leaves
            // the session waiting for the next announcement.
            if self.get_targets_answered(&message) {
                self.get_targets = None;
            }
            if self.session.is_none() && self.attach.is_none() {
                self.attach_to(sink, &target, 1)?;
            }
            return Ok(());
        }

        // A `getTargets` reply naming no page answers the recovery ask and
        // ends it: there is no page to attach to, and nothing else will ask.
        // A browser that holds no page is the state the shell cannot leave on
        // its own — the announcement that would restart the attach may never
        // come — so the exhaustion is recorded for the driver to arm its
        // recovery deadline on, instead of waiting for ever while the queue
        // sheds.
        if self.get_targets_answered(&message) {
            self.get_targets = None;
            self.exhausted = true;
            tracing::error!(
                "the browser holds no page target; there is no document to evaluate into until \
                 it announces a page again"
            );
            return Ok(());
        }

        if self.doc.note(&message) {
            self.sync_ready_and_drain(sink, false)?;
            return Ok(());
        }

        if let Some((payload, context_id)) = binding_called(&message) {
            if self.doc.guard.context_allows(Some(context_id)) && self.doc.guard.url_allows() {
                out.send(payload);
            } else if !self.warned_page_drop {
                self.warned_page_drop = true;
                tracing::warn!(
                    "dropping a page-to-compositor message: it did not come from \
                     the top frame's execution context, or the main frame's URL \
                     is not a file:/loopback origin; set {}=1 to allow a remote shell",
                    viewport_ipc::js::ALLOW_REMOTE_SHELL_ENV
                );
            }
            return Ok(());
        }

        if message.get("method").and_then(Value::as_str) == Some("Page.loadEventFired") {
            self.doc.gate.load_event_fired();
            self.sync_ready_and_drain(sink, true)?;
            return Ok(());
        }

        if let Some(error) = message.get("error") {
            if self.attach_refused(&message) {
                // Not a command going wrong: the page this session exists for
                // is not attached, so nothing else can be asked of it until the
                // attach is answered. Asking again is bounded, so each refusal
                // is a distinct attempt and is reported in its own right —
                // named, like any other refusal, by the record `answered` read
                // the method back from.
                tracing::warn!(
                    "the browser refused to attach to the page: {}",
                    Self::refusal_text(answered_id, answered, error)
                );
                self.attach_again(sink)?;
            } else if self.get_targets_refused(&message) {
                tracing::warn!(
                    "the browser refused Target.getTargets: {}",
                    Self::refusal_text(answered_id, answered, error)
                );
                self.ask_for_targets_again(sink)?;
            } else if let Some(line) = self.refusal_line(answered_id, answered, error) {
                tracing::warn!("{line}");
            }
        }
        Ok(())
    }

    /// Recover from DevTools messages the transport had to drop.
    ///
    /// Each obligation in `loss` names state only the lost message could have
    /// moved, and the question only the browser can answer about it. They are
    /// handled in the order the state they move arrives in a session: the
    /// document's frame first, then the context the bridge speaks through,
    /// then the load event that admits events into it, then the attachment
    /// itself.
    ///
    /// A lost frame-tree reply is the common case — it is guard-critical, so
    /// the transport reports it — and the way back is the same ask that was
    /// lost, not a reload: the document the reply would have described is
    /// still the one on screen.
    pub fn handle_loss(&mut self, sink: &mut impl CdpSink, loss: Loss) -> Result<()> {
        if loss.contains(Loss::FRAME_STATE) {
            self.handle_stale_guard(sink)?;
        }
        if loss.contains(Loss::CONTEXT) {
            tracing::warn!(
                "an execution context announcement was dropped; asking the browser for its \
                 contexts again"
            );
            self.reannounce_contexts(sink)?;
            // The re-announced context may replace the one the guard holds,
            // which closes the load gate — and the document's own load event
            // already fired, so the probe is what says whether it has to be
            // replaced by a reload.
            self.ask_document_state(sink)?;
        }
        if loss.contains(Loss::LOAD_EVENT) {
            // The load event is the only thing that opens the gate. What the
            // document's `readyState` says decides whether it is still
            // coming (`loading`) or was the announcement that was lost.
            self.ask_document_state(sink)?;
        }
        if loss.contains(Loss::DETACH) && self.session.is_some() {
            // Every command to a detached session is refused, and nothing
            // else will ask for the page again: the browser holds it, so ask
            // what targets it still has and attach afresh.
            tracing::warn!("the page detach was dropped; re-attaching the page");
            self.handle_detach(sink, None)?;
        }
        if loss.contains(Loss::PAGE_ANNOUNCEMENT)
            && self.session.is_none()
            && self.attach.is_none()
            && self.get_targets.is_none()
        {
            // The announcement that asks for the first attach. Chromium does
            // not repeat one for a page that already exists, so the browser
            // is asked what it holds instead.
            tracing::warn!("a page announcement was dropped; asking the browser for its targets");
            self.ask_for_targets(sink, 1)?;
        }
        if loss.contains(Loss::REPLY) {
            self.handle_dropped_reply(sink)?;
        }
        Ok(())
    }

    /// Ask the browser to report its execution contexts again.
    ///
    /// `Runtime.enable` reports every context that exists as it enables, so
    /// re-sending it is what asks for an announcement that was dropped —
    /// sending it once was enough the first time, and nothing else repeats
    /// `executionContextCreated` for a live document.
    fn reannounce_contexts(&mut self, sink: &mut impl CdpSink) -> Result<()> {
        let Some(session) = self.session.clone() else {
            // Nothing is attached; the install's own `Runtime.enable` is the
            // one that will report them.
            return Ok(());
        };
        Self::call_session(
            &mut self.commands,
            sink,
            &session,
            "Runtime.enable",
            json!({}),
        )
    }

    /// Ask the page what its document's `readyState` is, when a load event
    /// that would have said so was lost.
    ///
    /// The answer is the same one `install_bridge` asks for, and it is
    /// answered by the reply handler: `loading` means the load event is still
    /// ahead, and anything later means it already happened and only a reload
    /// can produce another.
    fn ask_document_state(&mut self, sink: &mut impl CdpSink) -> Result<()> {
        // One probe, one reply: asking again would leave the first answer
        // answered into a record that no longer waits for it.
        if self.ready_probe.is_some() {
            return Ok(());
        }
        let Some(session) = self.session.clone() else {
            return Ok(());
        };
        self.probe_document(sink, &session)
    }

    /// A reply to one of our commands was dropped before the session saw it.
    ///
    /// The transport knows a reply was lost but not which command it answered,
    /// and only one command is worth treating that way: the attach, whose
    /// request is made once — when the browser announces the page — and whose
    /// reply is the only thing that installs the bridge. A lost reply to
    /// anything else is asked for again by the work that needs it. So an
    /// outstanding attach is sent again, as a new request, and a session with
    /// none outstanding ignores this.
    pub fn handle_dropped_reply(&mut self, sink: &mut impl CdpSink) -> Result<()> {
        // Attach first: it is what installs the bridge, and a lost getTargets
        // reply is only worth re-asking when no attach is already outstanding
        // for the page it would have named.
        if self.attach.is_some() {
            return self.attach_again(sink);
        }
        // A lost readiness probe is the other answer nothing repeats, and the
        // gate waits on what it would have said: an already loaded page never
        // sends its load event, so the probe is asked again rather than left
        // outstanding for ever.
        if self.ready_probe.is_some() {
            if let Some(session) = self.session.clone() {
                return self.probe_document(sink, &session);
            }
        }
        self.ask_for_targets_again(sink)
    }

    /// Ask the browser for a page session, remembering what the reply will
    /// name.
    fn attach_to(&mut self, sink: &mut impl CdpSink, target: &str, attempts: u32) -> Result<()> {
        // The id comes from the same record every other command does, so a
        // refusal of the attach can name `Target.attachToTarget` like any
        // other refusal rather than printing a bare error.
        let id = self.commands.take("Target.attachToTarget");
        sink.send(&json!({
            "id": id,
            "method": "Target.attachToTarget",
            "params": {"targetId": target, "flatten": true},
        }))?;
        // A fresh attempt is a fresh budget: the exhaustion a spent attach
        // left behind belongs to the page that refused, not to this one.
        self.exhausted = false;
        self.attach = Some(Attach {
            id,
            target: target.to_owned(),
            attempts,
        });
        Ok(())
    }

    /// Whether this message is the browser refusing the attach that is out.
    fn attach_refused(&self, message: &Value) -> bool {
        let Some(attach) = self.attach.as_ref() else {
            return false;
        };
        message.get("error").is_some()
            && message.get("id").and_then(Value::as_i64) == Some(attach.id)
    }

    /// Ask the browser for the page session again, or stop asking.
    ///
    /// Reached when the outstanding request cannot be answered any more: an
    /// `error` naming it, or a reply the transport dropped. The request goes
    /// out again as a new one, to the same page, so an answer to the old id is
    /// no longer mistaken for the current attempt — and so a browser that
    /// refuses every attempt is not turned into a loop by the refusals
    /// themselves.
    fn attach_again(&mut self, sink: &mut impl CdpSink) -> Result<()> {
        let Some(attach) = self.attach.take() else {
            return Ok(());
        };
        if attach.attempts >= ATTACH_ATTEMPTS {
            // Nothing will ask again: the announcements that restart the
            // count may never come, and a cleared `attach` alone said
            // nothing. Leave the exhaustion standing for the driver to
            // arm its recovery deadline on — the queue sheds silently
            // for the life of the session otherwise.
            self.exhausted = true;
            tracing::error!(
                "the browser would not attach to the page in {} tries; there is no document \
                 to evaluate into until it announces a page again",
                attach.attempts
            );
            return Ok(());
        }
        tracing::warn!(
            "the browser has not answered Target.attachToTarget; asking again ({}/{ATTACH_ATTEMPTS})",
            attach.attempts + 1
        );
        self.attach_to(sink, &attach.target, attach.attempts + 1)
    }

    /// Ask the browser what targets it still holds, remembering what the reply
    /// will name.
    ///
    /// The id comes from the same record every other command does, so a
    /// refusal of the ask can name `Target.getTargets` like any other refusal.
    fn ask_for_targets(&mut self, sink: &mut impl CdpSink, attempts: u32) -> Result<()> {
        let id = self.commands.take("Target.getTargets");
        sink.send(&json!({
            "id": id,
            "method": "Target.getTargets",
            "params": {},
        }))?;
        self.get_targets = Some(GetTargets { id, attempts });
        Ok(())
    }

    /// Whether this message is the reply to the recovery ask that is out.
    fn get_targets_answered(&self, message: &Value) -> bool {
        let Some(ask) = self.get_targets.as_ref() else {
            return false;
        };
        message.get("id").and_then(Value::as_i64) == Some(ask.id)
            && message.pointer("/result/targetInfos").is_some()
    }

    /// Whether this message is the browser refusing the recovery ask that is out.
    fn get_targets_refused(&self, message: &Value) -> bool {
        let Some(ask) = self.get_targets.as_ref() else {
            return false;
        };
        message.get("error").is_some() && message.get("id").and_then(Value::as_i64) == Some(ask.id)
    }

    /// Ask for the targets again, or stop asking.
    ///
    /// Reached only while a recovery ask is outstanding and a page target has
    /// not been attached in the meantime: an `error` naming it, or a reply
    /// the transport dropped. Bounded like the attach, so a browser that
    /// refuses every ask is not turned into a loop by the refusals themselves.
    fn ask_for_targets_again(&mut self, sink: &mut impl CdpSink) -> Result<()> {
        if self.session.is_some() || self.attach.is_some() {
            return Ok(());
        }
        let Some(ask) = self.get_targets.take() else {
            return Ok(());
        };
        if ask.attempts >= GET_TARGETS_ATTEMPTS {
            // Bounded out: the ask was the only way back from a detach that
            // named no target, and a shell left waiting for an announcement
            // that may never come is the one state the driver cannot see.
            // Record it where `attach_exhausted` is read.
            self.exhausted = true;
            tracing::error!(
                "the browser would not list its targets in {} tries; there is no document \
                 to evaluate into until it announces a page again",
                ask.attempts
            );
            return Ok(());
        }
        tracing::warn!(
            "the browser has not answered Target.getTargets; asking again ({}/{GET_TARGETS_ATTEMPTS})",
            ask.attempts + 1
        );
        self.ask_for_targets(sink, ask.attempts + 1)
    }

    /// The line a refusal is reported as.
    ///
    /// The method and the command id go in the line because the browser's error
    /// says only what it objected to, not which of the session's commands it
    /// was answering.
    fn refusal_text(id: Option<i64>, answered: Option<&'static str>, error: &Value) -> String {
        let method = answered.unwrap_or(UNATTRIBUTED);
        match id {
            Some(id) => format!("devtools refused {method} (command {id}): {error}"),
            None => format!("devtools refused {method}: {error}"),
        }
    }

    /// Account for a refused command and return the line to log, if this
    /// refusal is the first of its method.
    ///
    /// A failing command is refused on every event it is sent for, so reporting
    /// each refusal would be the flood this replaces. The attach is the one
    /// exception: it is asked for a bounded number of times, and each refusal
    /// is a separate attempt, so the caller reports those per attempt through
    /// [`Self::refusal_text`] instead of this.
    fn refusal_line(
        &mut self,
        id: Option<i64>,
        answered: Option<&'static str>,
        error: &Value,
    ) -> Option<String> {
        let method = answered.unwrap_or(UNATTRIBUTED);
        if self.refused.contains(&method) {
            return None;
        }
        self.refused.push(method);
        Some(Self::refusal_text(id, answered, error))
    }

    fn trigger_reload(&mut self, sink: &mut impl CdpSink) -> Result<()> {
        if let Some(session) = reload_target(self.session.as_deref(), &mut self.pending_reload) {
            self.pending_reload = false;
            // The probe asked about the document this reload replaces; its
            // answer can no longer mean anything.
            self.ready_probe = None;
            self.ready = false;
            self.doc.gate.reload_requested();
            Self::call_session(
                &mut self.commands,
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
                if Self::drain_queued(&mut self.commands, sink, session, &mut self.queued).is_err()
                {
                    // A refused evaluate is this session going away underneath
                    // the drain — a reload, a detached page, a browser that is
                    // closing its pipe. The disconnect state is the one that
                    // holds the queue and shuts `ready` until a fresh page
                    // loads, so routing the failure there keeps every undelivered
                    // event instead of propagating an error whose caller exits
                    // the process and loses them. The error itself is logged by
                    // the drain (`drain_queued`); the queue is untouched here
                    // because the drain already requeued what it refused and
                    // left the tail behind it.
                    self.handle_disconnect();
                }
            } else if drop_disallowed_queue
                && self.doc.guard.main_url.is_some()
                && !self.doc.guard.url_allows()
                && !self.waiting_for_url
            {
                // The shed count is folded in here: this is the last moment
                // the queue's contents or its overflow are accounted for, and
                // a shell that never comes back has no later drain to report
                // them from.
                let discarded = self.queued.len().saturating_add(self.queued.take_dropped());
                self.queued.clear();
                if discarded > 0 {
                    tracing::warn!(
                        "dropping {discarded} queued compositor event(s): the shell left the allowed origin"
                    );
                }
            }
        }
        Ok(())
    }

    fn install_bridge(&mut self, sink: &mut impl CdpSink, session: &str) -> Result<()> {
        Self::call_session(&mut self.commands, sink, session, "Page.enable", json!({}))?;
        Self::call_session(
            &mut self.commands,
            sink,
            session,
            "Page.getFrameTree",
            json!({}),
        )?;
        Self::call_session(
            &mut self.commands,
            sink,
            session,
            "Runtime.enable",
            json!({}),
        )?;
        Self::call_session(
            &mut self.commands,
            sink,
            session,
            "Runtime.addBinding",
            json!({"name": viewport_ipc::js::BINDING}),
        )?;
        Self::call_session(
            &mut self.commands,
            sink,
            session,
            "Page.addScriptToEvaluateOnNewDocument",
            json!({"source": viewport_ipc::js::BRIDGE_SHIM}),
        )?;
        Self::evaluate_session(
            &mut self.commands,
            sink,
            session,
            viewport_ipc::js::BRIDGE_SHIM,
        )?;
        // Whether the document had already run its own scripts before any of
        // this reached it. The answer arrives after everything above (one
        // ordered pipe per session), so a `loading` page still has its load
        // event ahead of it, while an `interactive`/`complete` one never will:
        // its replace-by-reload is the only way to get a document the shim was
        // in place for.
        self.probe_document(sink, session)
    }

    /// Ask the page which `document.readyState` the bridge was installed into.
    fn probe_document(&mut self, sink: &mut impl CdpSink, session: &str) -> Result<()> {
        let id = self.commands.take("Runtime.evaluate");
        sink.send(&json!({
            "id": id,
            "sessionId": session,
            "method": "Runtime.evaluate",
            "params": {
                "expression": "document.readyState",
                "returnByValue": true,
            },
        }))?;
        self.ready_probe = Some(id);
        Ok(())
    }

    fn drain_queued(
        commands: &mut Commands,
        sink: &mut impl CdpSink,
        session: &str,
        queued: &mut EventQueue,
    ) -> std::result::Result<(), ()> {
        // One at a time, oldest first, and put back the one the browser would
        // not take. A failed evaluate is the session going away underneath the
        // drain — a reload or a browser crash — and the events that had not
        // been reached yet are still the document's to receive once it is back.
        // `drain()` would have shed them: breaking out of its iterator removes
        // everything it had not yielded.
        while let Some(json) = queued.pop() {
            let script = viewport_ipc::js::dispatch(&json);
            if Self::evaluate_session(commands, sink, session, &script).is_err() {
                tracing::warn!(
                    "the browser refused an evaluate while draining the queued \
                     compositor events; holding them until the page is back"
                );
                queued.requeue(json);
                return Err(());
            }
        }
        // Past the queue's bound the oldest events are gone and the page will
        // never see them, so the count is said out loud here — once, when the
        // page can finally receive anything, and not once per shed: a desktop
        // behind a document that never loads sheds hundreds of a second and
        // every line would be the same line. The count is left for a later
        // drain when the loop above fails part-way, since it was not reported.
        let dropped = queued.take_dropped();
        if dropped > 0 {
            tracing::warn!(
                "the page loaded after {dropped} queued compositor event(s) had been dropped"
            );
        }
        Ok(())
    }

    /// Send a command addressed to the browser rather than to a page session.
    fn call_target(
        commands: &mut Commands,
        sink: &mut impl CdpSink,
        method: &'static str,
        params: Value,
    ) -> Result<()> {
        let id = commands.take(method);
        sink.send(&json!({"id": id, "method": method, "params": params}))
    }

    fn call_session(
        commands: &mut Commands,
        sink: &mut impl CdpSink,
        session: &str,
        method: &'static str,
        params: Value,
    ) -> Result<()> {
        let id = commands.take(method);
        sink.send(&json!({
            "id": id,
            "sessionId": session,
            "method": method,
            "params": params,
        }))
    }

    fn evaluate_session(
        commands: &mut Commands,
        sink: &mut impl CdpSink,
        session: &str,
        script: &str,
    ) -> Result<()> {
        Self::call_session(
            commands,
            sink,
            session,
            "Runtime.evaluate",
            json!({"expression": script, "awaitPromise": false, "returnByValue": false}),
        )
    }
}

/// The session id in a reply to `Target.attachToTarget`.
pub fn attached_session(message: &Value) -> Option<String> {
    message
        .get("result")?
        .get("sessionId")?
        .as_str()
        .map(str::to_owned)
}

/// Whether a reply to the `document.readyState` probe says the page had
/// already finished running its own scripts when the bridge was installed.
///
/// `loading` is the one answer that leaves the load event ahead: `Page.enable`
/// was already sent, so it will arrive and drain the queue. `interactive`
/// already means the HTML parser is done — the shell's classic scripts have
/// run, and `data/shell/state.js` read
/// `window.webkit?.messageHandlers?.viewport` before the shim existed — and
/// `complete` is the same page with nothing left to wait on. Either way the
/// event will never come, so the caller reloads instead of waiting.
pub fn ready_state_missed_bridge(reply: &Value) -> bool {
    matches!(
        reply
            .pointer("/result/result/value")
            .and_then(Value::as_str),
        Some("interactive" | "complete")
    )
}

/// Whether a DevTools message answers one of our commands rather than
/// reporting something the browser did.
///
/// A reply names the request it answers and carries no `method`; everything the
/// browser sends on its own is the other way round. The transport uses this to
/// tell a lost answer — which nothing will repeat — from a lost event.
pub fn is_reply(message: &Value) -> bool {
    message.get("method").is_none() && message.get("id").is_some()
}

/// The session id a `Target.detachedFromTarget` says was detached, and the
/// target it was attached to.
///
/// The browser sends this for every session it lets go of — not only this
/// machine's page — and it arrives on the root session even when the detach
/// is of a child attached with `flatten`, so the caller has to match it
/// against the id it holds. A session that has been detached is one every
/// command is refused with "Session with given id not found", which is what
/// makes the matching matter. The target is what the page is attached afresh
/// by; a browser that does not name it leaves only the targets the browser
/// still holds, which `Target.getTargets` lists.
pub fn detached_session(message: &Value) -> Option<(&str, Option<&str>)> {
    if message.get("method")?.as_str()? != "Target.detachedFromTarget" {
        return None;
    }
    let params = message.get("params")?;
    let session = params.get("sessionId")?.as_str()?;
    Some((session, params.get("targetId").and_then(Value::as_str)))
}

/// The target id of a page, from `Target.targetCreated` or `Target.getTargets`.
///
/// The two messages name a page differently: a creation event carries one
/// `targetInfo`, a `getTargets` reply carries a `targetInfos` list. Both are
/// recognised here so a reply to the recovery ask is treated exactly like a
/// fresh announcement — attach to the first page it names, and ignore every
/// other kind of target.
pub fn page_target(message: &Value) -> Option<String> {
    if let Some(info) = message.pointer("/params/targetInfo") {
        if info.get("type")?.as_str()? != "page" {
            return None;
        }
        return info.get("targetId")?.as_str().map(str::to_owned);
    }
    let infos = message.pointer("/result/targetInfos")?.as_array()?;
    infos
        .iter()
        .find(|info| info.get("type").and_then(Value::as_str) == Some("page"))
        .and_then(|info| {
            info.get("targetId")
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
}

/// The payload of a `Runtime.bindingCalled` for our binding, and the execution
/// context that called it.
pub fn binding_called(message: &Value) -> Option<(String, i64)> {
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

#[cfg(test)]
mod tests {
    use super::*;

    /// A `Target.attachToTarget` the browser refuses leaves the session with
    /// nothing to evaluate into, and asking again is the only way back: the
    /// attach is what installs the bridge, and no other message asks for it.
    /// `attaching` used to be cleared only by a successful reply, so one
    /// refusal was permanent — the page target had already been announced
    /// once and would not be announced again.
    #[test]
    fn a_refused_attach_is_asked_for_again() {
        let mut cdp = MockCdp::default();
        let out = MockOutbound::default();
        let mut session = CdpSession::new();

        let target = json!({
            "method": "Target.targetCreated",
            "params": {"targetInfo": {"targetId": "T1", "type": "page"}},
        });
        session
            .handle_cdp(&mut cdp, &out, target)
            .expect("page target");
        let first = cdp.sent.last().cloned().expect("an attach went out");
        assert_eq!(first["method"], "Target.attachToTarget");
        let refused = first["id"].as_i64().expect("the request id");

        session
            .handle_cdp(
                &mut cdp,
                &out,
                json!({
                    "id": refused,
                    "error": {"code": -32601, "message": "No target with given id found"},
                }),
            )
            .expect("the refusal");

        let retry = cdp.sent.last().cloned().expect("a second attach went out");
        assert_eq!(retry["method"], "Target.attachToTarget");
        assert_eq!(
            retry["params"]["targetId"], "T1",
            "the same page is asked for"
        );
        assert_ne!(retry["id"], json!(refused), "as a fresh request");

        cdp.sent.clear();
        session
            .handle_cdp(&mut cdp, &out, json!({"result": {"sessionId": "S1"}}))
            .expect("the retried attach");
        assert_eq!(session.session.as_deref(), Some("S1"));
        assert_eq!(cdp.methods().first().copied(), Some("Page.enable"));
    }

    fn page_created(target: &str) -> Value {
        json!({
            "method": "Target.targetCreated",
            "params": {"targetInfo": {"targetId": target, "type": "page"}},
        })
    }

    /// An error for a command that is not the attach is no reason to ask for
    /// the attach again: its own reply may still be on its way.
    #[test]
    fn an_error_for_another_command_leaves_the_attach_alone() {
        let mut cdp = MockCdp::default();
        let out = MockOutbound::default();
        let mut session = CdpSession::new();

        session
            .handle_cdp(&mut cdp, &out, page_created("T1"))
            .expect("page target");
        let attach = cdp.sent.last().expect("an attach went out");
        let attach_id = attach["id"].as_i64().expect("the request id");
        cdp.sent.clear();

        session
            .handle_cdp(
                &mut cdp,
                &out,
                json!({"id": attach_id + 1, "error": {"code": -32000, "message": "nope"}}),
            )
            .expect("the refusal");
        assert!(
            cdp.sent.is_empty(),
            "someone else's error is not an unanswered attach"
        );
        let pending = session.attach.as_ref().expect("the attach is still out");
        assert_eq!(pending.id, attach_id);
        assert_eq!(pending.attempts, 1);
    }

    /// A browser that refuses every attempt is not asked for ever, and a page
    /// announced afterwards is a fresh start rather than another answer to the
    /// same request.
    #[test]
    fn a_refused_attach_is_asked_for_a_bounded_number_of_times() {
        let mut cdp = MockCdp::default();
        let out = MockOutbound::default();
        let mut session = CdpSession::new();

        session
            .handle_cdp(&mut cdp, &out, page_created("T1"))
            .expect("page target");
        let mut sent = 1;
        let mut last_id = cdp.sent.last().expect("the first attach")["id"]
            .as_i64()
            .expect("the request id");
        cdp.sent.clear();

        loop {
            session
                .handle_cdp(
                    &mut cdp,
                    &out,
                    json!({
                        "id": last_id,
                        "error": {"code": -32601, "message": "No target with given id found"},
                    }),
                )
                .expect("the refusal");
            let Some(next) = cdp.sent.last().cloned() else {
                break;
            };
            assert_eq!(next["method"], "Target.attachToTarget");
            last_id = next["id"].as_i64().expect("the request id");
            cdp.sent.clear();
            sent += 1;
        }

        assert_eq!(
            sent, ATTACH_ATTEMPTS as usize,
            "the number of attempts is bounded"
        );
        assert!(
            session.attach.is_none(),
            "and the session has stopped waiting for a reply"
        );
        assert!(
            session.attach_exhausted(),
            "…but a bounded exhaustion must still be visible to the caller: \
             nothing else asks for the attach, so the session cannot wait for \
             an announcement that may never come — the driver arms recovery \
             on this"
        );

        cdp.sent.clear();
        session
            .handle_cdp(&mut cdp, &out, page_created("T1"))
            .expect("the page announced again");
        assert_eq!(
            cdp.methods(),
            ["Target.attachToTarget"],
            "a page announcement is another opportunity, not another answer"
        );
    }

    /// The dropped-reply path takes the same bounded road as a refusal: each
    /// lost reply re-asks, and the last one leaves the attach exhausted rather
    /// than merely cleared — a cleared attach says nothing, which is why the
    /// shell waited for ever while its queue shed.
    #[test]
    fn a_dropped_reply_exhausts_the_bounded_attach_too() {
        let mut cdp = MockCdp::default();
        let out = MockOutbound::default();
        let mut session = CdpSession::new();

        session.handle_disconnect();
        assert!(
            !session.attach_exhausted(),
            "a disconnect is not an exhaustion"
        );

        session
            .handle_cdp(&mut cdp, &out, page_created("T1"))
            .expect("page target");
        for _ in 1..ATTACH_ATTEMPTS {
            session
                .handle_dropped_reply(&mut cdp)
                .expect("the lost reply");
        }
        assert_eq!(
            session.attach.as_ref().map(|attach| attach.attempts),
            Some(ATTACH_ATTEMPTS),
            "the last attempt is outstanding"
        );
        assert!(!session.attach_exhausted());

        session
            .handle_dropped_reply(&mut cdp)
            .expect("the final lost reply");
        assert!(session.attach.is_none());
        assert!(
            session.attach_exhausted(),
            "a lost reply on the last attempt is the same exhaustion as a refusal"
        );

        // The budget is per-attached-page, not per-process: a disconnect
        // clears the exhaustion with the attachment it belonged to.
        session.handle_disconnect();
        assert!(!session.attach_exhausted());
    }

    /// A failed `install_bridge` is the transport ending mid-install: the
    /// attach reply was taken (`attach` cleared, `session` not yet stored) and
    /// a pipe write failed part-way through Page.enable / Runtime.addBinding /
    /// the shim evaluate.
    ///
    /// The caller gets the error — a `CdpSink` that refuses a write is a pipe
    /// that has ended, and the driver answers it with `Shell::lost` rather
    /// than by exiting — and the half-installed page is not kept: the session
    /// id was spent on a document with no binding, and evaluating the desktop
    /// into it would be worse than waiting for the next attach. That next
    /// attach is what the restarted browser announces, which is why the
    /// session is left in the state a startup is in rather than flagged as
    /// exhausted: nothing here waits for an announcement that will not come.
    #[test]
    fn a_failed_install_bridge_keeps_no_half_installed_page() {
        let out = MockOutbound::default();
        let mut session = CdpSession::new();

        // Fail the shim evaluate install_bridge ends on — the only
        // Runtime.evaluate it sends.
        let mut failing = FailingCdp::failing_at(1);
        let error = session
            .handle_cdp(
                &mut failing,
                &out,
                json!({"id": 1, "result": {"sessionId": "S1"}}),
            )
            .expect_err("a failed install is reported to the caller");
        assert!(format!("{error}").contains("went away"), "{error}");
        assert_eq!(session.session, None, "the half-installed page is not kept");
        assert!(session.attach.is_none());
        assert!(
            !session.attach_exhausted(),
            "the driver restarts the browser on this error; an exhaustion would \
             only be another wait on top of that"
        );

        // A later attach installs cleanly.
        let mut cdp = MockCdp::default();
        session
            .handle_cdp(&mut cdp, &out, json!({"result": {"sessionId": "S2"}}))
            .expect("a later attach installs cleanly");
        assert_eq!(session.session.as_deref(), Some("S2"));
        assert!(!session.attach_exhausted());
    }

    /// What the transport may drop without a recovery obligation, and what it
    /// may not: the four lifecycle messages and the frame bookkeeping each
    /// move state nothing else in the session asks for again.
    #[test]
    fn a_dropped_message_is_classified_by_what_only_it_can_move() {
        assert_eq!(
            loss_of(&json!({"method": "Page.loadEventFired"})),
            Loss::LOAD_EVENT
        );
        assert_eq!(
            loss_of(&json!({"method": "Runtime.executionContextCreated", "params": {}})),
            Loss::CONTEXT,
            "the context the bridge speaks through"
        );
        assert_eq!(
            loss_of(&json!({
                "method": "Target.detachedFromTarget",
                "params": {"sessionId": "S1"},
            })),
            Loss::DETACH
        );
        assert_eq!(
            loss_of(&page_created("T1")),
            Loss::PAGE_ANNOUNCEMENT,
            "the announcement that asks for the first attach"
        );
        assert_eq!(
            loss_of(&json!({
                "method": "Target.targetCreated",
                "params": {"targetInfo": {"targetId": "W1", "type": "service_worker"}},
            })),
            Loss::NOTHING,
            "a target the shell never attaches to is announced again"
        );
        assert_eq!(
            loss_of(&frame_tree_msg("file:///shell/index.html")),
            Loss::FRAME_STATE
        );
        assert_eq!(
            loss_of(&json!({
                "method": "Page.frameNavigated",
                "params": {"frame": {"id": "main", "url": "file:///shell/index.html"}},
            })),
            Loss::FRAME_STATE
        );
        assert_eq!(
            loss_of(&json!({"method": "Runtime.executionContextsCleared"})),
            Loss::FRAME_STATE
        );
        assert_eq!(loss_of(&json!({"id": 7, "result": {}})), Loss::REPLY);
        assert_eq!(
            loss_of(&json!({"method": "Runtime.consoleAPICalled", "params": {}})),
            Loss::NOTHING,
            "a page's own chatter is not a loss the shell has to answer"
        );
        assert_eq!(
            loss_of(&json!({
                "method": "Runtime.bindingCalled",
                "params": {"name": viewport_ipc::js::BINDING, "payload": "{}"},
            })),
            Loss::NOTHING
        );

        // Several drops before the loop looks are one set, and the set says
        // which obligations it holds.
        let both = Loss::FRAME_STATE.union(Loss::REPLY);
        assert!(both.contains(Loss::REPLY));
        assert!(both.contains(Loss::FRAME_STATE));
        assert!(!both.contains(Loss::LOAD_EVENT));
        assert_eq!(Loss::from_bits(both.bits()), both);
        assert!(Loss::none().is_nothing());
    }

    /// The lost load event is the one whose recovery has to ask the document:
    /// `Page.loadEventFired` is what opens the gate, and a document that has
    /// already loaded will never send it again.
    #[test]
    fn a_lost_load_event_is_answered_by_the_documents_own_state() {
        let mut cdp = MockCdp::default();
        let out = MockOutbound::default();
        let mut session = CdpSession::new();

        session
            .handle_cdp(&mut cdp, &out, json!({"result": {"sessionId": "S1"}}))
            .expect("attach");
        // The install's own probe is answered first: this test is about the
        // load event that never arrived, not about the install.
        let install_probe = session.ready_probe.expect("the install probe");
        session
            .handle_cdp(
                &mut cdp,
                &out,
                json!({"id": install_probe, "result": {"result": {"type": "string", "value": "loading"}}}),
            )
            .expect("probe answer");
        session
            .handle_cdp(&mut cdp, &out, frame_tree_msg("file:///shell/index.html"))
            .expect("frame tree");
        session
            .handle_cdp(&mut cdp, &out, main_context_msg(1))
            .expect("context");
        assert!(!session.ready, "the load event never arrived");

        cdp.sent.clear();
        session
            .handle_loss(&mut cdp, Loss::LOAD_EVENT)
            .expect("the loss");
        assert_eq!(
            cdp.methods(),
            ["Runtime.evaluate"],
            "the page is asked what state its document is in"
        );
        assert_eq!(
            cdp.evaluated_expressions(),
            ["document.readyState"],
            "the question install_bridge already knows how to read"
        );
        let probe = session.ready_probe.expect("a recovery probe is out");

        // `complete` is the load event that was lost: only a reload produces
        // a document that announces it again.
        cdp.sent.clear();
        session
            .handle_cdp(
                &mut cdp,
                &out,
                json!({"id": probe, "result": {"result": {"type": "string", "value": "complete"}}}),
            )
            .expect("probe answer");
        assert_eq!(cdp.methods(), ["Page.reload"]);
        assert!(!session.ready, "the reloaded document has not loaded yet");
    }

    /// A page still loading is not a page to reload: the load event this
    /// session is waiting for is still ahead of it.
    #[test]
    fn a_lost_load_event_on_a_page_still_loading_waits_for_it() {
        let mut cdp = MockCdp::default();
        let out = MockOutbound::default();
        let mut session = settled_session(&mut cdp, &out);
        // The gate is shut for a document that has not loaded, whatever else
        // the fixture says.
        session.doc.gate.reload_requested();
        session.ready = false;

        cdp.sent.clear();
        session
            .handle_loss(&mut cdp, Loss::LOAD_EVENT)
            .expect("the loss");
        let probe = session.ready_probe.expect("a recovery probe is out");

        cdp.sent.clear();
        session
            .handle_cdp(
                &mut cdp,
                &out,
                json!({"id": probe, "result": {"result": {"type": "string", "value": "loading"}}}),
            )
            .expect("probe answer");
        assert!(
            cdp.sent.is_empty(),
            "the load event is still coming; nothing has to be replaced"
        );

        // …and it arrives, which is the whole of the recovery.
        session
            .handle_cdp(&mut cdp, &out, json!({"method": "Page.loadEventFired"}))
            .expect("load");
        assert!(session.ready);
    }

    /// The common loss is a frame-tree reply, and it must not cost a reload:
    /// the ask that was lost is asked again, and the loaded document it
    /// describes stays where it is.
    #[test]
    fn a_lost_frame_tree_reply_is_asked_again_without_a_reload() {
        let mut cdp = MockCdp::default();
        let out = MockOutbound::default();
        let mut session = settled_session(&mut cdp, &out);

        cdp.sent.clear();
        session
            .handle_loss(&mut cdp, Loss::FRAME_STATE)
            .expect("the loss");
        assert_eq!(
            cdp.methods(),
            ["Page.getFrameTree"],
            "the ask that was lost, and nothing else"
        );

        cdp.sent.clear();
        session
            .handle_cdp(&mut cdp, &out, frame_tree_msg("file:///shell/index.html"))
            .expect("frame tree");
        assert!(
            session.ready,
            "the loaded document's gate reopens on the fresh frame tree"
        );
        assert!(
            cdp.sent.is_empty(),
            "a dropped frame-tree reply is not a reason to reload the shell"
        );
    }

    /// `Runtime.executionContextCreated` is the only announcement of the
    /// context the bridge speaks through, and `Runtime.enable` is the only
    /// thing that reports the contexts that exist.
    #[test]
    fn a_lost_context_announcement_asks_for_the_contexts_again() {
        let mut cdp = MockCdp::default();
        let out = MockOutbound::default();
        let mut session = settled_session(&mut cdp, &out);

        cdp.sent.clear();
        session
            .handle_loss(&mut cdp, Loss::CONTEXT)
            .expect("the loss");
        assert_eq!(
            cdp.methods(),
            ["Runtime.enable", "Runtime.evaluate"],
            "the contexts are asked for again, and the document's state is asked \
             about the gate the announcement may close"
        );
        let probe = session.ready_probe.expect("a recovery probe is out");

        // The re-announcement names the context the guard already holds: the
        // gate stays open and the answer costs nothing.
        cdp.sent.clear();
        session
            .handle_cdp(&mut cdp, &out, main_context_msg(1))
            .expect("the re-announced context");
        session
            .handle_cdp(
                &mut cdp,
                &out,
                json!({"id": probe, "result": {"result": {"type": "string", "value": "complete"}}}),
            )
            .expect("probe answer");
        assert!(session.ready);
        assert!(
            cdp.sent.is_empty(),
            "the document was already loaded and admitted; nothing is reloaded"
        );

        // A re-announcement that replaces the main context closes the gate,
        // and then the probe's answer is what recovers it.
        cdp.sent.clear();
        session
            .handle_loss(&mut cdp, Loss::CONTEXT)
            .expect("the second loss");
        session
            .handle_cdp(&mut cdp, &out, main_context_msg(2))
            .expect("a replacing context");
        assert!(
            !session.ready,
            "a replaced context closes the gate until the document loads again"
        );
        let probe = session.ready_probe.expect("a second probe is out");
        cdp.sent.clear();
        session
            .handle_cdp(
                &mut cdp,
                &out,
                json!({"id": probe, "result": {"result": {"type": "string", "value": "complete"}}}),
            )
            .expect("probe answer");
        assert_eq!(
            cdp.methods(),
            ["Page.reload"],
            "the load event that would reopen the gate already fired"
        );
    }

    /// A detach nothing else repeats: the page session is gone, the browser
    /// still holds the page, and the only way back is to ask what it holds.
    #[test]
    fn a_lost_detach_asks_for_the_targets_and_attaches_again() {
        let mut cdp = MockCdp::default();
        let out = MockOutbound::default();
        let mut session = settled_session(&mut cdp, &out);

        cdp.sent.clear();
        session
            .handle_loss(&mut cdp, Loss::DETACH)
            .expect("the loss");
        assert_eq!(cdp.methods(), ["Target.getTargets"]);
        assert_eq!(session.session, None, "the dead session is forgotten");
        let ask = cdp.sent[0]["id"].as_i64().expect("the ask id");

        cdp.sent.clear();
        session
            .handle_cdp(
                &mut cdp,
                &out,
                json!({
                    "id": ask,
                    "result": {"targetInfos": [{"targetId": "T1", "type": "page"}]},
                }),
            )
            .expect("the targets");
        assert_eq!(cdp.methods(), ["Target.attachToTarget"]);
        assert_eq!(cdp.sent[0]["params"]["targetId"], "T1");
    }

    /// A page announcement is what asks for the first attach, and Chromium
    /// does not repeat one for a page that already exists — so a dropped one
    /// is answered by asking, and only while there is nothing attached.
    #[test]
    fn a_lost_page_announcement_asks_the_browser_what_it_holds() {
        let mut cdp = MockCdp::default();
        let out = MockOutbound::default();
        let mut session = CdpSession::new();

        cdp.sent.clear();
        session
            .handle_loss(&mut cdp, Loss::PAGE_ANNOUNCEMENT)
            .expect("the loss");
        assert_eq!(cdp.methods(), ["Target.getTargets"]);

        // Attached: an announcement for another target is not news, and the
        // recovery must not take the live page down.
        let mut cdp = MockCdp::default();
        let mut session = settled_session(&mut cdp, &out);
        cdp.sent.clear();
        session
            .handle_loss(&mut cdp, Loss::PAGE_ANNOUNCEMENT)
            .expect("the loss");
        assert!(cdp.sent.is_empty());
        assert_eq!(session.session.as_deref(), Some("S1"));
    }

    /// A reply the transport dropped never reaches the session, so the attach
    /// it answered is asked for again — the one command whose answer nothing
    /// else repeats.
    #[test]
    fn a_dropped_reply_asks_for_the_attach_again() {
        let mut cdp = MockCdp::default();
        let out = MockOutbound::default();
        let mut session = CdpSession::new();

        session
            .handle_cdp(&mut cdp, &out, page_created("T1"))
            .expect("page target");
        cdp.sent.clear();

        session
            .handle_dropped_reply(&mut cdp)
            .expect("the lost reply");
        let retry = cdp.sent.last().cloned().expect("a second attach went out");
        assert_eq!(retry["method"], "Target.attachToTarget");
        assert_eq!(retry["params"]["targetId"], "T1");
        assert_eq!(
            session.attach.as_ref().map(|attach| attach.attempts),
            Some(2)
        );

        // Attached: there is no attach outstanding for a lost reply to have
        // answered. The readiness probe is answered first, because it is the
        // one other reply the session would ask for again.
        session
            .handle_cdp(&mut cdp, &out, json!({"result": {"sessionId": "S1"}}))
            .expect("attach");
        let probe = session.ready_probe.expect("the readiness probe went out");
        session
            .handle_cdp(
                &mut cdp,
                &out,
                json!({
                    "id": probe,
                    "result": {"result": {"type": "string", "value": "loading"}},
                }),
            )
            .expect("the probe answer");
        cdp.sent.clear();
        session
            .handle_dropped_reply(&mut cdp)
            .expect("an unrelated lost reply");
        assert!(cdp.sent.is_empty());
    }

    /// A retried attach can be answered after the reply it was retried for
    /// turns up late: the bridge is installed once, in the session that came
    /// first, and the duplicate is let go again instead of being left
    /// attached in the browser for the process's life — a session with the
    /// bridge installed that answers nothing.
    #[test]
    fn a_second_attach_reply_does_not_install_the_bridge_twice() {
        let mut cdp = MockCdp::default();
        let out = MockOutbound::default();
        let mut session = CdpSession::new();

        session
            .handle_cdp(&mut cdp, &out, json!({"result": {"sessionId": "S1"}}))
            .expect("attach");
        cdp.sent.clear();
        session
            .handle_cdp(&mut cdp, &out, json!({"result": {"sessionId": "S2"}}))
            .expect("the late answer to a retried attach");

        assert_eq!(
            session.session.as_deref(),
            Some("S1"),
            "the first session keeps the bridge"
        );
        assert_eq!(
            cdp.methods(),
            ["Target.detachFromTarget"],
            "the duplicate is let go: no second `addBinding` set is installed, \
             and an orphaned session is not left attached in the browser"
        );
        assert_eq!(
            cdp.sent[0]["params"]["sessionId"], "S2",
            "the session the browser is told to drop is the duplicate, not the live one"
        );
    }

    #[test]
    fn replies_are_told_apart_from_events() {
        assert!(is_reply(&json!({"id": 3, "result": {}})));
        assert!(is_reply(&json!({"id": 3, "error": {"code": -1}})));
        assert!(!is_reply(&json!({"method": "Page.loadEventFired"})));
        assert!(!is_reply(&json!({
            "method": "Runtime.bindingCalled",
            "params": {"name": viewport_ipc::js::BINDING, "payload": "{}"},
        })));
    }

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

    /// A `getTargets` reply names its targets as a list, not one `targetInfo`:
    /// the first page in it is the page, wherever in the list it sits, and a
    /// list holding no page names nothing.
    #[test]
    fn a_page_target_is_read_from_a_get_targets_reply() {
        let reply = json!({
            "id": 3,
            "result": {"targetInfos": [
                {"targetId": "def", "type": "service_worker"},
                {"targetId": "abc", "type": "page"},
                {"targetId": "ghi", "type": "page"},
            ]},
        });
        assert_eq!(page_target(&reply).as_deref(), Some("abc"));

        let no_page = json!({
            "id": 3,
            "result": {"targetInfos": [{"targetId": "def", "type": "service_worker"}]},
        });
        assert_eq!(page_target(&no_page), None);
        assert_eq!(page_target(&json!({"id": 3, "result": {}})), None);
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
        let mut session = CdpSession::new();

        session.start(&mut cdp).expect("start");
        assert_eq!(cdp.methods(), ["Target.setDiscoverTargets"]);

        session
            .handle_compositor_event(&mut cdp, r#"{"type":"view.added","id":1}"#.into())
            .expect("queue before attach");
        assert_eq!(session.queued.len(), 1);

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
                "Runtime.evaluate",
            ],
            "the install, then the ready-state probe that tells a pre-loaded page apart"
        );
        assert!(!session.ready);
        assert_eq!(session.queued.len(), 1);

        cdp.sent.clear();
        session
            .handle_cdp(&mut cdp, &out, frame_tree_msg("file:///shell/index.html"))
            .expect("frame tree");
        session
            .handle_cdp(&mut cdp, &out, main_context_msg(7))
            .expect("context");
        assert!(cdp.sent.is_empty());
        assert_eq!(session.queued.len(), 1);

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
        let mut session = CdpSession::new();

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
        let mut session = CdpSession::new();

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

        cdp.sent.clear();
        session
            .handle_compositor_event(&mut cdp, r#"{"type":"view.focused","id":3}"#.into())
            .expect("queued while stale");
        assert!(cdp.sent.is_empty());
        assert_eq!(session.queued.len(), 1);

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

    /// A pipe that drops takes the document with it and leaves the queue where
    /// it is. What arrives while no page is up is what a reconnect exists to
    /// keep, and it is replayed by the load event of the page that comes back.
    #[test]
    fn a_dropped_transport_keeps_queued_events_for_the_next_attach() {
        let mut cdp = MockCdp::default();
        let out = MockOutbound::default();
        let mut session = CdpSession::new();

        // A page that is up: attached, enabled, loaded, on an allowed URL.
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
        assert!(session.is_ready());

        // The transport ended. Everything that names the old document goes;
        // the attachment is forgotten so the next browser is attached afresh.
        session.handle_disconnect();
        assert!(!session.is_ready());
        assert_eq!(session.session, None);
        assert!(session.waiting_for_url);
        assert_eq!(session.doc.guard.main_url, None);

        cdp.sent.clear();
        session
            .handle_compositor_event(&mut cdp, r#"{"type":"view.added","id":2}"#.into())
            .expect("an event while there is no page");
        assert_eq!(session.queued.len(), 1, "queued rather than dropped");
        assert!(
            cdp.sent.is_empty(),
            "nothing is evaluated into a document that is gone"
        );

        // The browser that comes back is a new page session, and the bridge is
        // installed into it from scratch — `Page.enable` and the binding
        // register again, which is the page target being enabled again.
        session
            .handle_cdp(&mut cdp, &out, json!({"result": {"sessionId": "S2"}}))
            .expect("attach to the new page");
        assert_eq!(cdp.methods().first().copied(), Some("Page.enable"));
        assert_eq!(session.session.as_deref(), Some("S2"));
        assert!(!session.is_ready(), "the new document has not loaded yet");
        assert_eq!(session.queued.len(), 1, "held until it has");

        cdp.sent.clear();
        session
            .handle_cdp(&mut cdp, &out, frame_tree_msg("file:///shell/index.html"))
            .expect("fresh frame tree");
        session
            .handle_cdp(&mut cdp, &out, main_context_msg(9))
            .expect("new context");
        session
            .handle_cdp(&mut cdp, &out, json!({"method": "Page.loadEventFired"}))
            .expect("load");
        assert!(session.is_ready());
        assert!(session.queued.is_empty());
        assert_eq!(
            cdp.evaluated_expressions(),
            [viewport_ipc::js::dispatch(
                r#"{"type":"view.added","id":2}"#
            )]
        );
    }

    #[test]
    fn disallowed_origin_drops_events_and_clears_queue_on_load() {
        let mut cdp = MockCdp::default();
        let out = MockOutbound::default();
        let mut session = CdpSession::new();

        session
            .handle_compositor_event(&mut cdp, r#"{"type":"queued.before.nav"}"#.into())
            .expect("queued");
        session
            .handle_cdp(&mut cdp, &out, json!({"result": {"sessionId": "S1"}}))
            .expect("attach");
        cdp.sent.clear();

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

        session
            .handle_compositor_event(&mut cdp, r#"{"type":"secret.clipboard"}"#.into())
            .expect("dropped");
        assert!(session.warned_event_drop);
        assert!(
            !session.warned_page_drop,
            "a dropped compositor event is not a refused page message"
        );
        assert_eq!(session.queued.len(), 1);

        session
            .handle_cdp(&mut cdp, &out, json!({"method": "Page.loadEventFired"}))
            .expect("load remote");
        assert!(!session.ready);
        assert!(session.queued.is_empty());
        assert!(cdp.sent.is_empty());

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
        assert!(
            session.warned_page_drop,
            "the refused page message is reported on its own flag"
        );
        assert!(
            session.warned_event_drop,
            "and it does not take the dropped-event flag with it"
        );
    }

    /// Events queued while the page loads reach it in order, and only once.
    #[test]
    fn allowed_url_before_attach_preserves_queued_events_until_load() {
        let mut cdp = MockCdp::default();
        let out = MockOutbound::default();
        let mut session = CdpSession::new();

        session
            .handle_compositor_event(&mut cdp, r#"{"type":"view.added","id":1}"#.into())
            .expect("queued before attach");
        assert_eq!(session.queued.len(), 1);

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

    /// A browser whose session goes away under the drain: the `fail_at`-th
    /// `Runtime.evaluate` is refused, which is what a closed DevTools pipe
    /// looks like from inside the state machine.
    struct FailingCdp {
        sent: Vec<Value>,
        fail_at: usize,
        evaluates: usize,
    }

    impl FailingCdp {
        fn failing_at(fail_at: usize) -> Self {
            Self {
                sent: Vec::new(),
                fail_at,
                evaluates: 0,
            }
        }

        fn evaluated_expressions(&self) -> Vec<&str> {
            self.sent
                .iter()
                .filter(|msg| msg.get("method").and_then(Value::as_str) == Some("Runtime.evaluate"))
                .filter_map(|msg| msg.pointer("/params/expression").and_then(Value::as_str))
                .collect()
        }
    }

    impl CdpSink for FailingCdp {
        fn send(&mut self, message: &Value) -> Result<()> {
            if message.get("method").and_then(Value::as_str) == Some("Runtime.evaluate") {
                self.evaluates += 1;
                if self.evaluates == self.fail_at {
                    anyhow::bail!("the page session went away");
                }
            }
            self.sent.push(message.clone());
            Ok(())
        }
    }

    /// A session attached to a shell document that has already loaded.
    fn ready_session(cdp: &mut MockCdp, out: &MockOutbound) -> CdpSession {
        let mut session = CdpSession::new();
        session
            .handle_cdp(cdp, out, json!({"result": {"sessionId": "S1"}}))
            .expect("attach");
        session
            .handle_cdp(cdp, out, frame_tree_msg("file:///shell/index.html"))
            .expect("frame tree");
        session
            .handle_cdp(cdp, out, main_context_msg(1))
            .expect("context");
        session
            .handle_cdp(cdp, out, json!({"method": "Page.loadEventFired"}))
            .expect("load");
        assert!(session.ready, "the fixture shell document is loaded");
        session
    }

    /// [`ready_session`] with the install's readiness probe answered, so a
    /// recovery probe is not mistaken for one that is already outstanding.
    fn settled_session(cdp: &mut MockCdp, out: &MockOutbound) -> CdpSession {
        let mut session = ready_session(cdp, out);
        session.ready_probe = None;
        session
    }

    /// A refusal is attributed to the command it answers — the browser's
    /// payload carries only an id — and a method that keeps being refused is
    /// reported once, not once per event: `Runtime.evaluate` runs on every
    /// compositor event, so a line per refusal is a line per event.
    #[test]
    fn a_refused_command_is_named_and_a_repeating_refusal_is_reported_once() {
        let mut cdp = MockCdp::default();
        let out = MockOutbound::default();
        let mut session = ready_session(&mut cdp, &out);

        let command_id = |cdp: &MockCdp| {
            cdp.sent.last().expect("a command")["id"]
                .as_i64()
                .expect("every command carries an id")
        };
        let mut refused = Vec::new();

        for _ in 0..3 {
            cdp.sent.clear();
            session
                .handle_compositor_event(&mut cdp, r#"{"type":"view.added","id":1}"#.into())
                .expect("evaluate");
            let id = command_id(&cdp);
            refused.push(id);
            session
                .handle_cdp(
                    &mut cdp,
                    &out,
                    json!({"id": id, "error": {"code": -32000, "message": "Target closed"}}),
                )
                .expect("a refusal is not the session's own error");
        }
        assert_eq!(
            session.refused,
            ["Runtime.evaluate"],
            "one line for the method, not one per refused command"
        );
        assert!(
            session
                .commands
                .unanswered
                .iter()
                .all(|(id, _)| !refused.contains(id)),
            "a refusal answers its command, so its id does not stay in flight"
        );

        // The first refusal names the command and the method; another method's
        // first refusal is still reported, and its repeat is not.
        assert_eq!(
            session
                .refusal_line(Some(11), Some("Page.reload"), &json!({"code": -1}))
                .as_deref(),
            Some(r#"devtools refused Page.reload (command 11): {"code":-1}"#),
        );
        assert_eq!(
            session.refusal_line(Some(12), Some("Page.reload"), &json!({"code": -1})),
            None,
            "the second refusal of the same command is dropped"
        );
        assert_eq!(
            session
                .refusal_line(None, None, &json!({"code": -32601}))
                .as_deref(),
            Some(r#"devtools refused an unknown command: {"code":-32601}"#),
            "an id nobody sent is still reported, without inventing a method"
        );
    }

    /// The record of in-flight commands is bounded: a browser that stops
    /// answering must not grow it, and the newest commands stay attributable.
    #[test]
    fn a_browser_that_never_answers_does_not_grow_the_command_record() {
        let mut cdp = MockCdp::default();
        let out = MockOutbound::default();
        let mut session = CdpSession::new();

        session
            .handle_cdp(&mut cdp, &out, json!({"result": {"sessionId": "S1"}}))
            .expect("attach");
        assert!(session.commands.unanswered.len() <= MAX_UNANSWERED);
        for _ in 0..(MAX_UNANSWERED * 2) {
            session
                .handle_compositor_event(&mut cdp, r#"{"type":"view.added","id":1}"#.into())
                .expect("queued until the document loads");
        }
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
            session.commands.unanswered.len(),
            MAX_UNANSWERED,
            "the record is capped, not grown by an unanswered flood"
        );
        // The newest command is still the one a refusal would name.
        let newest = session.commands.unanswered.back().copied();
        let sent = cdp.sent.last().expect("the last evaluate")["id"].as_i64();
        assert_eq!(newest.map(|(id, _)| id), sent);
        assert_eq!(newest.map(|(_, method)| method), Some("Runtime.evaluate"));
    }

    /// Events that arrive while the shell document is still loading are held,
    /// and delivered in arrival order once it has loaded.
    #[test]
    fn events_queued_while_the_page_loads_are_delivered_in_order_once_it_does() {
        let mut cdp = MockCdp::default();
        let out = MockOutbound::default();
        let mut session = CdpSession::new();

        session
            .handle_cdp(&mut cdp, &out, json!({"result": {"sessionId": "S1"}}))
            .expect("attach");
        // Attaching installs the bridge, which is itself one evaluate.
        cdp.sent.clear();
        for event in ["view.added", "view.focused", "output.layout"] {
            session
                .handle_compositor_event(&mut cdp, format!(r#"{{"type":"{event}"}}"#))
                .expect("queued while the page loads");
        }
        assert_eq!(session.queued.len(), 3);
        assert!(cdp.evaluated_expressions().is_empty());

        // Frame bookkeeping names the document; it is not the document loading.
        session
            .handle_cdp(&mut cdp, &out, frame_tree_msg("file:///shell/index.html"))
            .expect("frame tree");
        session
            .handle_cdp(&mut cdp, &out, main_context_msg(1))
            .expect("context");
        assert!(!session.ready);
        assert_eq!(session.queued.len(), 3, "bookkeeping drains nothing");

        cdp.sent.clear();
        session
            .handle_cdp(&mut cdp, &out, json!({"method": "Page.loadEventFired"}))
            .expect("load");
        assert!(session.ready);
        assert!(session.queued.is_empty());
        assert_eq!(
            cdp.evaluated_expressions(),
            [
                viewport_ipc::js::dispatch(r#"{"type":"view.added"}"#),
                viewport_ipc::js::dispatch(r#"{"type":"view.focused"}"#),
                viewport_ipc::js::dispatch(r#"{"type":"output.layout"}"#),
            ],
            "the queue is delivered oldest first, and only once"
        );
    }

    /// The load has fired and the drain is running when the browser refuses an
    /// evaluate — the session going away underneath it. Everything the drain
    /// had not reached must still be queued, in order, for the next attempt,
    /// and the session must be in the disconnect state — `ready` shut, the
    /// session forgotten — so nothing else is evaluated into the page that is
    /// gone. The failure is logged and held here rather than returned: the
    /// caller exits the process on an error, and the queue is exactly what a
    /// reconnect exists to keep.
    #[test]
    fn a_load_that_finishes_before_the_drain_completes_keeps_the_undelivered_events() {
        let mut cdp = MockCdp::default();
        let out = MockOutbound::default();
        let mut session = ready_session(&mut cdp, &out);

        // A reload lands; the page is rebuilding, so events wait behind it.
        session
            .handle_compositor_event(&mut cdp, r#"{"type":"shell.reload"}"#.into())
            .expect("reload");
        for event in ["first", "second", "third"] {
            session
                .handle_compositor_event(&mut cdp, format!(r#"{{"type":"{event}"}}"#))
                .expect("queued during the reload");
        }
        assert_eq!(session.queued.len(), 3);

        // The new document loads, and the second evaluate is refused.
        let mut failing = FailingCdp::failing_at(2);
        session
            .handle_cdp(&mut failing, &out, json!({"method": "Page.loadEventFired"}))
            .expect("a refused evaluate during the drain is held, not propagated to the caller");
        assert_eq!(
            failing.evaluated_expressions(),
            [viewport_ipc::js::dispatch(r#"{"type":"first"}"#)],
            "the event before the failure was delivered"
        );
        assert_eq!(
            session.queued.len(),
            2,
            "a drain that broke off must keep the events it had not delivered"
        );
        assert!(
            !session.is_ready(),
            "a failed drain leaves the session not ready, not evaluating into a gone page"
        );
        assert_eq!(
            session.session, None,
            "the disconnect state forgets the session that went away"
        );
        assert!(
            session.waiting_for_url,
            "and holds events until a fresh frame tree names the document"
        );

        // The next page to attach and load is a fresh document, so it is read
        // in from scratch — attach, frame tree, context, load — and its load
        // drains what the failed drain kept, in order.
        let mut cdp = MockCdp::default();
        session
            .handle_cdp(&mut cdp, &out, json!({"result": {"sessionId": "S2"}}))
            .expect("attach to the fresh page");
        assert_eq!(session.session.as_deref(), Some("S2"));
        assert!(!session.is_ready(), "the fresh document has not loaded yet");
        assert_eq!(
            session.queued.len(),
            2,
            "held until it has, behind the fresh load gate"
        );
        session
            .handle_cdp(&mut cdp, &out, frame_tree_msg("file:///shell/index.html"))
            .expect("fresh frame tree");
        session
            .handle_cdp(&mut cdp, &out, main_context_msg(9))
            .expect("new context");
        cdp.sent.clear();
        session
            .handle_cdp(&mut cdp, &out, json!({"method": "Page.loadEventFired"}))
            .expect("the fresh page's load");
        assert!(session.ready);
        assert!(session.queued.is_empty());
        assert_eq!(
            cdp.evaluated_expressions(),
            [
                viewport_ipc::js::dispatch(r#"{"type":"second"}"#),
                viewport_ipc::js::dispatch(r#"{"type":"third"}"#),
            ],
            "the retry resumes where the failed drain stopped, in order"
        );
    }

    /// A refused evaluate on the direct path — a live page, one compositor
    /// event, the sink refusing it — is the same session going away, and must
    /// land in the same place: the event held in the queue, `ready` shut, the
    /// session forgotten, and `Ok` to the caller, so the process that would
    /// have exited on the error keeps the event for the next page.
    #[test]
    fn a_refused_evaluate_holds_the_event_and_enters_the_disconnect_state() {
        let mut cdp = MockCdp::default();
        let out = MockOutbound::default();
        let mut session = ready_session(&mut cdp, &out);
        assert!(session.is_ready());

        let mut failing = FailingCdp::failing_at(1);
        session
            .handle_compositor_event(&mut failing, r#"{"type":"view.added","id":5}"#.into())
            .expect("a refused evaluate is held, not propagated to the caller");
        assert!(
            failing.evaluated_expressions().is_empty(),
            "the refused event never reached the page"
        );
        assert_eq!(
            session.queued.len(),
            1,
            "the event is held for the next page, not dropped"
        );
        assert!(!session.is_ready(), "the session is no longer ready");
        assert_eq!(session.session, None, "the gone session is forgotten");
        assert!(session.waiting_for_url);

        // An event that arrives while there is no page queues behind it
        // instead of being evaluated into a context that no longer exists.
        cdp.sent.clear();
        session
            .handle_compositor_event(&mut cdp, r#"{"type":"view.focused","id":6}"#.into())
            .expect("queued while disconnected");
        assert!(cdp.sent.is_empty());
        assert_eq!(session.queued.len(), 2);

        // The fresh page drains both, oldest first, on its load.
        session
            .handle_cdp(&mut cdp, &out, json!({"result": {"sessionId": "S2"}}))
            .expect("attach to the fresh page");
        session
            .handle_cdp(&mut cdp, &out, frame_tree_msg("file:///shell/index.html"))
            .expect("fresh frame tree");
        session
            .handle_cdp(&mut cdp, &out, main_context_msg(3))
            .expect("new context");
        cdp.sent.clear();
        session
            .handle_cdp(&mut cdp, &out, json!({"method": "Page.loadEventFired"}))
            .expect("load");
        assert!(session.ready);
        assert!(session.queued.is_empty());
        assert_eq!(
            cdp.evaluated_expressions(),
            [
                viewport_ipc::js::dispatch(r#"{"type":"view.added","id":5}"#),
                viewport_ipc::js::dispatch(r#"{"type":"view.focused","id":6}"#),
            ]
        );
    }

    /// A refused page-to-compositor message and a dropped compositor event are
    /// two different losses, and each gets its own once-per-session warning:
    /// the first says the page is not allowed to speak, the second says the
    /// desktop's own events are being thrown away. Sharing one flag let a
    /// single refused iframe binding call — the page's own chatter — silence
    /// the warning that the shell is receiving nothing.
    #[test]
    fn a_refused_page_message_does_not_silence_the_dropped_event_warning() {
        let mut cdp = MockCdp::default();
        let out = MockOutbound::default();
        let mut session = ready_session(&mut cdp, &out);

        // A subframe calls the binding: refused, and reported on its own flag.
        session
            .handle_cdp(
                &mut cdp,
                &out,
                json!({
                    "method": "Runtime.bindingCalled",
                    "params": {
                        "name": viewport_ipc::js::BINDING,
                        "payload": r#"{"type":"view.close"}"#,
                        "executionContextId": 99,
                    },
                }),
            )
            .expect("refused binding call");
        assert!(session.warned_page_drop);
        assert!(
            !session.warned_event_drop,
            "a page's own refusal says nothing about the compositor's events"
        );

        // The document then navigates away, and a desktop event arrives: it is
        // dropped at the door and has to be reported in its own right.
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
            .handle_compositor_event(&mut cdp, r#"{"type":"secret.clipboard"}"#.into())
            .expect("dropped event");
        assert!(
            session.warned_event_drop,
            "the dropped desktop event must still be reported after a refused page message"
        );
    }

    /// A second reload can land before the first one's document has loaded.
    /// Both reach the engine, the queue survives both, and the single load
    /// that follows drains it exactly once.
    #[test]
    fn a_second_reload_before_the_first_loads_keeps_the_queue_and_drains_it_once() {
        let mut cdp = MockCdp::default();
        let out = MockOutbound::default();
        let mut session = ready_session(&mut cdp, &out);

        cdp.sent.clear();
        session
            .handle_compositor_event(&mut cdp, r#"{"type":"shell.reload"}"#.into())
            .expect("first reload");
        session
            .handle_compositor_event(&mut cdp, r#"{"type":"view.added"}"#.into())
            .expect("queued after the first reload");
        session
            .handle_compositor_event(&mut cdp, r#"{"type":"shell.reload"}"#.into())
            .expect("second reload");
        session
            .handle_compositor_event(&mut cdp, r#"{"type":"view.focused"}"#.into())
            .expect("queued after the second reload");

        assert_eq!(
            cdp.methods(),
            ["Page.reload", "Page.reload"],
            "each reload reaches the engine once"
        );
        assert!(!session.ready);
        assert_eq!(
            session.queued.len(),
            2,
            "a reload does not throw away what has not been delivered"
        );

        session
            .handle_cdp(&mut cdp, &out, frame_tree_msg("file:///shell/index.html"))
            .expect("frame tree");
        session
            .handle_cdp(&mut cdp, &out, main_context_msg(2))
            .expect("new context");
        assert!(!session.ready, "a committed navigation is not a load");
        assert_eq!(session.queued.len(), 2);

        cdp.sent.clear();
        session
            .handle_cdp(&mut cdp, &out, json!({"method": "Page.loadEventFired"}))
            .expect("load");
        assert!(session.ready);
        assert_eq!(
            cdp.evaluated_expressions(),
            [
                viewport_ipc::js::dispatch(r#"{"type":"view.added"}"#),
                viewport_ipc::js::dispatch(r#"{"type":"view.focused"}"#),
            ]
        );

        cdp.sent.clear();
        session
            .handle_cdp(&mut cdp, &out, json!({"method": "Page.loadEventFired"}))
            .expect("a further load");
        assert!(
            cdp.evaluated_expressions().is_empty(),
            "a drained queue is not delivered twice"
        );
    }

    /// The page session ends while the browser does not: a renderer crash, a
    /// tab that went away. The document the bridge was evaluating into is
    /// gone, so the gates have to shut and the events that arrive meanwhile
    /// have to wait — and because the browser is still there, the page that
    /// is still in it is attached afresh rather than a new browser started.
    #[test]
    fn a_detached_page_session_is_handled_as_a_disconnect() {
        let mut cdp = MockCdp::default();
        let out = MockOutbound::default();
        let mut session = ready_session(&mut cdp, &out);

        cdp.sent.clear();
        session
            .handle_cdp(
                &mut cdp,
                &out,
                json!({
                    "method": "Target.detachedFromTarget",
                    "params": {"sessionId": "S1", "targetId": "T1"},
                }),
            )
            .expect("detach");

        assert!(!session.is_ready(), "nothing is ready without a page");
        assert_eq!(
            session.session, None,
            "the session id names a document that is gone"
        );
        assert!(session.waiting_for_url);
        assert_eq!(session.doc.guard.main_url, None);
        // The browser is still there, so the page that is still in it is
        // attached again rather than waited for.
        assert_eq!(
            cdp.sent
                .last()
                .and_then(|m| m.get("params"))
                .and_then(|p| p.get("targetId"))
                .and_then(Value::as_str),
            Some("T1"),
            "the target the detach named is the one attached afresh"
        );
        assert_eq!(
            cdp.methods()
                .into_iter()
                .filter(|m| *m == "Target.attachToTarget")
                .count(),
            1,
            "one attach, not one per event"
        );

        // What the desktop says meanwhile queues instead of being evaluated
        // into a session the browser has already forgotten — which is what
        // used to log a refusal per event.
        cdp.sent.clear();
        session
            .handle_compositor_event(&mut cdp, r#"{"type":"view.added","id":4}"#.into())
            .expect("an event while there is no page");
        assert!(cdp.sent.is_empty());
        assert_eq!(session.queued.len(), 1);

        // The target announced again is attached afresh, and its load is what
        // delivers what queued.
        session
            .handle_cdp(&mut cdp, &out, json!({"result": {"sessionId": "S2"}}))
            .expect("re-attach");
        assert_eq!(session.session.as_deref(), Some("S2"));
        assert!(!session.is_ready(), "the new document has not loaded yet");

        cdp.sent.clear();
        session
            .handle_cdp(&mut cdp, &out, frame_tree_msg("file:///shell/index.html"))
            .expect("frame tree");
        session
            .handle_cdp(&mut cdp, &out, main_context_msg(5))
            .expect("context");
        session
            .handle_cdp(&mut cdp, &out, json!({"method": "Page.loadEventFired"}))
            .expect("load");
        assert!(session.is_ready());
        assert_eq!(
            cdp.evaluated_expressions(),
            [viewport_ipc::js::dispatch(
                r#"{"type":"view.added","id":4}"#
            )]
        );
    }

    /// The browser announces every session it detaches, and this machine
    /// attached to one page. A detach of any other session is not the shell's
    /// document going away and must not take the live page down with it.
    #[test]
    fn a_detach_of_another_session_leaves_the_page_alone() {
        let mut cdp = MockCdp::default();
        let out = MockOutbound::default();
        let mut session = ready_session(&mut cdp, &out);

        cdp.sent.clear();
        session
            .handle_cdp(
                &mut cdp,
                &out,
                json!({
                    "method": "Target.detachedFromTarget",
                    "params": {"sessionId": "someone-else", "targetId": "T9"},
                }),
            )
            .expect("another target's detach");
        assert!(session.is_ready());
        assert_eq!(session.session.as_deref(), Some("S1"));
        assert!(cdp.sent.is_empty(), "no re-attach is asked for");

        cdp.sent.clear();
        session
            .handle_compositor_event(&mut cdp, r#"{"type":"view.focused","id":4}"#.into())
            .expect("evaluated into the page that is still there");
        assert_eq!(
            cdp.evaluated_expressions(),
            [viewport_ipc::js::dispatch(
                r#"{"type":"view.focused","id":4}"#
            )]
        );
    }

    /// A re-attach lands on a page that finished loading long ago: the fast
    /// `file://` document — or the live page re-attached after a detach —
    /// never sends another `Page.loadEventFired`, and the shim reached it
    /// after `data/shell/state.js` had read the bridge away. The readiness
    /// probe is what tells that page apart from one still loading, and the
    /// reload is the only document the shim can be in place for.
    #[test]
    fn an_attach_to_an_already_loaded_page_reloads_it() {
        let mut cdp = MockCdp::default();
        let out = MockOutbound::default();
        let mut session = CdpSession::new();

        session
            .handle_cdp(&mut cdp, &out, json!({"result": {"sessionId": "S1"}}))
            .expect("attach");
        let probe = session.ready_probe.expect("the readiness probe went out");
        let sent = cdp
            .sent
            .iter()
            .find(|message| message["id"] == json!(probe))
            .expect("the probe is on the wire");
        assert_eq!(sent["method"], "Runtime.evaluate");
        assert_eq!(sent["sessionId"], "S1");
        assert_eq!(sent["params"]["expression"], "document.readyState");
        assert_eq!(
            sent["params"]["returnByValue"],
            json!(true),
            "the answer has to come back in the reply, not be evaluated again"
        );

        cdp.sent.clear();
        session
            .handle_cdp(
                &mut cdp,
                &out,
                json!({
                    "id": probe,
                    "sessionId": "S1",
                    "result": {"result": {"type": "string", "value": "complete"}},
                }),
            )
            .expect("the probe answer");
        assert_eq!(
            cdp.methods(),
            ["Page.reload"],
            "a page that already loaded is reloaded, not waited on"
        );
        assert!(
            !session.ready,
            "the replacement document has not loaded yet"
        );
        assert!(session.ready_probe.is_none());
        assert!(
            !session.pending_reload,
            "the reload went to the live session, not the pre-attach holding pen"
        );

        // And the reloaded document drains on its own load, exactly as any
        // other document's does.
        session
            .handle_compositor_event(&mut cdp, r#"{"type":"view.added","id":9}"#.into())
            .expect("queued during the reload");
        assert_eq!(session.queued.len(), 1);
        session
            .handle_cdp(&mut cdp, &out, frame_tree_msg("file:///shell/index.html"))
            .expect("frame tree");
        session
            .handle_cdp(&mut cdp, &out, main_context_msg(1))
            .expect("context");
        assert!(!session.ready);
        session
            .handle_cdp(&mut cdp, &out, json!({"method": "Page.loadEventFired"}))
            .expect("load");
        assert!(session.ready);
        assert_eq!(
            cdp.evaluated_expressions(),
            [viewport_ipc::js::dispatch(
                r#"{"type":"view.added","id":9}"#
            )]
        );
    }

    /// A page that is still loading will send the load event the gate waits
    /// for, so the probe answer must not reload it.
    #[test]
    fn an_attach_to_a_page_still_loading_waits_for_its_own_load_event() {
        let mut cdp = MockCdp::default();
        let out = MockOutbound::default();
        let mut session = CdpSession::new();

        session
            .handle_cdp(&mut cdp, &out, json!({"result": {"sessionId": "S1"}}))
            .expect("attach");
        let probe = session.ready_probe.expect("the readiness probe went out");
        cdp.sent.clear();
        session
            .handle_cdp(
                &mut cdp,
                &out,
                json!({
                    "id": probe,
                    "sessionId": "S1",
                    "result": {"result": {"type": "string", "value": "loading"}},
                }),
            )
            .expect("the probe answer");
        assert!(
            cdp.sent.is_empty(),
            "a document that is still loading sends its own load event"
        );
        assert!(!session.ready);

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
    }

    /// A lost readiness probe is the other reply nothing repeats: leaving it
    /// outstanding would leave a pre-loaded page waiting for a load event
    /// that never comes, so the ask goes out again.
    #[test]
    fn a_lost_readiness_probe_is_asked_again() {
        let mut cdp = MockCdp::default();
        let out = MockOutbound::default();
        let mut session = CdpSession::new();

        session
            .handle_cdp(&mut cdp, &out, json!({"result": {"sessionId": "S1"}}))
            .expect("attach");
        let first = session.ready_probe.expect("the readiness probe went out");
        cdp.sent.clear();

        session
            .handle_dropped_reply(&mut cdp)
            .expect("the lost reply");
        let retry = cdp.sent.last().cloned().expect("a second probe went out");
        assert_eq!(retry["method"], "Runtime.evaluate");
        assert_eq!(retry["params"]["expression"], "document.readyState");
        assert_ne!(retry["id"].as_i64(), Some(first), "as a fresh request");
        assert!(session.ready_probe.is_some());
    }

    /// A flattened browser carries sessions this machine is not attached to.
    /// Their events must not move the shell's bookkeeping: without the
    /// session check, a page's own attached session could navigate the main
    /// frame away — revoking the bridge — or call the binding from a context
    /// id that happens to match the shell's.
    #[test]
    fn another_sessions_events_cannot_move_the_shell_document() {
        let mut cdp = MockCdp::default();
        let out = MockOutbound::default();
        let mut session = ready_session(&mut cdp, &out);

        session
            .handle_cdp(
                &mut cdp,
                &out,
                json!({
                    "sessionId": "OTHER",
                    "method": "Page.frameNavigated",
                    "params": {"frame": {"id": "main", "url": "https://example.com/"}},
                }),
            )
            .expect("another session's navigation");
        assert!(
            session.is_ready(),
            "another session's document is not the shell's"
        );
        assert_eq!(
            session.doc.guard.main_url.as_deref(),
            Some("file:///shell/index.html")
        );
        assert!(session.doc.guard.url_allows());
        assert_eq!(session.doc.guard.main_context, Some(1));

        session
            .handle_cdp(
                &mut cdp,
                &out,
                json!({
                    "sessionId": "OTHER",
                    "method": "Runtime.bindingCalled",
                    "params": {
                        "name": viewport_ipc::js::BINDING,
                        "payload": r#"{"type":"view.close"}"#,
                        "executionContextId": 1,
                    },
                }),
            )
            .expect("another session's binding call");
        assert!(
            out.sent.borrow().is_empty(),
            "a foreign session's message reached the compositor"
        );
    }

    /// Message ids are per session, so a reply from another one that collides
    /// with an id this session has in flight must not consume it: the real
    /// answer is still owed, and a refusal naming that id has to find the
    /// command it belongs to.
    #[test]
    fn a_reply_from_another_session_does_not_consume_our_command() {
        let mut cdp = MockCdp::default();
        let out = MockOutbound::default();
        let mut session = ready_session(&mut cdp, &out);

        cdp.sent.clear();
        session
            .handle_compositor_event(&mut cdp, r#"{"type":"view.added"}"#.into())
            .expect("evaluate");
        let id = cdp.sent.last().expect("the evaluate")["id"]
            .as_i64()
            .expect("the request id");

        session
            .handle_cdp(
                &mut cdp,
                &out,
                json!({"id": id, "sessionId": "OTHER", "result": {}}),
            )
            .expect("another session's reply");
        assert!(
            session
                .commands
                .unanswered
                .iter()
                .any(|(sent, _)| *sent == id),
            "a foreign session's reply answered a command it never received"
        );
    }

    /// A browser that does not name the target on the detach leaves nothing
    /// to attach to directly, so the session asks what targets the browser
    /// still holds: a page that already exists is not announced again, and
    /// waiting for `Target.targetCreated` alone would wedge the shell. The
    /// gates still shut and hold the events until the reply's page attaches
    /// and loads.
    #[test]
    fn a_detach_without_a_target_asks_for_the_targets_the_browser_still_holds() {
        let mut cdp = MockCdp::default();
        let out = MockOutbound::default();
        let mut session = ready_session(&mut cdp, &out);

        cdp.sent.clear();
        session
            .handle_cdp(
                &mut cdp,
                &out,
                json!({
                    "method": "Target.detachedFromTarget",
                    "params": {"sessionId": "S1"},
                }),
            )
            .expect("detach without a target");
        assert!(!session.is_ready());
        assert_eq!(
            cdp.methods(),
            ["Target.getTargets"],
            "the browser is asked what it still holds, rather than waited on"
        );
        let ask = cdp.sent.last().cloned().expect("the recovery ask");
        let ask_id = ask["id"].as_i64().expect("the request id");

        session
            .handle_compositor_event(&mut cdp, r#"{"type":"view.added"}"#.into())
            .expect("queued");
        assert_eq!(session.queued.len(), 1);

        // The reply names the page that stayed alive: it is attached afresh,
        // exactly like a freshly announced one.
        cdp.sent.clear();
        session
            .handle_cdp(
                &mut cdp,
                &out,
                json!({
                    "id": ask_id,
                    "result": {"targetInfos": [{"targetId": "T2", "type": "page"}]},
                }),
            )
            .expect("the targets reply");
        assert_eq!(
            cdp.sent
                .last()
                .and_then(|m| m.get("params"))
                .and_then(|p| p.get("targetId"))
                .and_then(Value::as_str),
            Some("T2"),
            "the page the reply named is attached"
        );
        assert!(
            session.get_targets.is_none(),
            "the recovery ask is answered"
        );

        // And its load delivers what queued meanwhile.
        session
            .handle_cdp(&mut cdp, &out, json!({"result": {"sessionId": "S2"}}))
            .expect("re-attach");
        cdp.sent.clear();
        session
            .handle_cdp(&mut cdp, &out, frame_tree_msg("file:///shell/index.html"))
            .expect("frame tree");
        session
            .handle_cdp(&mut cdp, &out, main_context_msg(3))
            .expect("context");
        session
            .handle_cdp(&mut cdp, &out, json!({"method": "Page.loadEventFired"}))
            .expect("load");
        assert!(session.is_ready());
        assert_eq!(
            cdp.evaluated_expressions(),
            [viewport_ipc::js::dispatch(r#"{"type":"view.added"}"#)]
        );
    }

    /// A detach that names no target, answered by a browser holding no page:
    /// there is nothing to attach to, the ask is over, and the session waits
    /// for the next announcement — exactly as a detach whose target is gone
    /// with the document does.
    #[test]
    fn a_detach_without_a_target_and_no_page_waits_for_the_next_announcement() {
        let mut cdp = MockCdp::default();
        let out = MockOutbound::default();
        let mut session = ready_session(&mut cdp, &out);

        cdp.sent.clear();
        session
            .handle_cdp(
                &mut cdp,
                &out,
                json!({
                    "method": "Target.detachedFromTarget",
                    "params": {"sessionId": "S1"},
                }),
            )
            .expect("detach without a target");
        let ask_id = cdp.sent.last().expect("the recovery ask")["id"]
            .as_i64()
            .expect("the request id");

        cdp.sent.clear();
        session
            .handle_cdp(
                &mut cdp,
                &out,
                json!({
                    "id": ask_id,
                    "result": {"targetInfos": [{"targetId": "W1", "type": "service_worker"}]},
                }),
            )
            .expect("a reply naming no page");
        assert!(cdp.sent.is_empty(), "there is no page to attach to");
        assert!(
            session.get_targets.is_none(),
            "the recovery ask is answered"
        );
        assert!(
            session.attach_exhausted(),
            "a browser holding no page is the state the driver must arm recovery on: \
             nothing else will ask, and the queue would shed for ever"
        );
        assert!(!session.is_ready());

        session
            .handle_compositor_event(&mut cdp, r#"{"type":"view.added"}"#.into())
            .expect("queued");
        assert_eq!(session.queued.len(), 1);

        session
            .handle_cdp(
                &mut cdp,
                &out,
                json!({
                    "method": "Target.targetCreated",
                    "params": {"targetInfo": {"targetId": "T2", "type": "page"}},
                }),
            )
            .expect("announced");
        assert_eq!(
            cdp.sent
                .last()
                .and_then(|m| m.get("params"))
                .and_then(|p| p.get("targetId"))
                .and_then(Value::as_str),
            Some("T2"),
            "the announced page is attached"
        );
    }

    /// A page announced while the recovery ask is still out attaches once:
    /// the ask is for the same page, so its late reply must not attach it
    /// again.
    #[test]
    fn a_page_announced_while_the_recovery_ask_is_out_is_attached_once() {
        let mut cdp = MockCdp::default();
        let out = MockOutbound::default();
        let mut session = ready_session(&mut cdp, &out);

        cdp.sent.clear();
        session
            .handle_cdp(
                &mut cdp,
                &out,
                json!({
                    "method": "Target.detachedFromTarget",
                    "params": {"sessionId": "S1"},
                }),
            )
            .expect("detach without a target");
        let ask_id = cdp.sent.last().cloned().expect("the recovery ask")["id"]
            .as_i64()
            .expect("the request id");

        cdp.sent.clear();
        session
            .handle_cdp(&mut cdp, &out, page_created("T2"))
            .expect("announced");
        assert_eq!(cdp.methods(), ["Target.attachToTarget"]);

        session
            .handle_cdp(
                &mut cdp,
                &out,
                json!({
                    "id": ask_id,
                    "result": {"targetInfos": [{"targetId": "T2", "type": "page"}]},
                }),
            )
            .expect("the late reply to the recovery ask");
        assert_eq!(
            cdp.methods(),
            ["Target.attachToTarget"],
            "the page is not attached twice"
        );
        assert!(
            session.get_targets.is_none(),
            "the recovery ask is answered"
        );
    }

    /// A `Target.getTargets` the browser refuses is asked for again, bounded
    /// like the attach: the ask is the only way back from a detach that named
    /// no target, and no other message repeats it.
    #[test]
    fn a_refused_recovery_ask_is_asked_for_again_a_bounded_number_of_times() {
        let mut cdp = MockCdp::default();
        let out = MockOutbound::default();
        let mut session = ready_session(&mut cdp, &out);

        session
            .handle_cdp(
                &mut cdp,
                &out,
                json!({
                    "method": "Target.detachedFromTarget",
                    "params": {"sessionId": "S1"},
                }),
            )
            .expect("detach without a target");
        let mut sent = 1;
        let mut last_id = cdp.sent.last().expect("the first ask")["id"]
            .as_i64()
            .expect("the request id");
        cdp.sent.clear();

        loop {
            session
                .handle_cdp(
                    &mut cdp,
                    &out,
                    json!({
                        "id": last_id,
                        "error": {"code": -32000, "message": "nope"},
                    }),
                )
                .expect("the refusal");
            let Some(next) = cdp.sent.last().cloned() else {
                break;
            };
            assert_eq!(next["method"], "Target.getTargets");
            last_id = next["id"].as_i64().expect("the request id");
            cdp.sent.clear();
            sent += 1;
        }

        assert_eq!(
            sent, GET_TARGETS_ATTEMPTS as usize,
            "the number of attempts is bounded"
        );
        assert!(
            session.get_targets.is_none(),
            "and the session has stopped waiting for a reply"
        );
        assert!(
            session.attach_exhausted(),
            "a bounded-out recovery ask leaves the session with no page and \
             nothing that will ask again, which is what the driver must see"
        );

        cdp.sent.clear();
        session
            .handle_cdp(&mut cdp, &out, page_created("T2"))
            .expect("the page announced afterwards");
        assert_eq!(
            cdp.methods(),
            ["Target.attachToTarget"],
            "a page announcement is another opportunity"
        );
        assert!(
            !session.attach_exhausted(),
            "a fresh page announcement is a fresh budget"
        );
    }

    /// A reply to the recovery ask that the transport dropped never reaches
    /// the session, so the ask is sent again — after an outstanding attach
    /// has had first claim on the lost reply, which is the one that installs
    /// the bridge.
    #[test]
    fn a_dropped_recovery_reply_asks_for_the_targets_again() {
        let mut cdp = MockCdp::default();
        let out = MockOutbound::default();
        let mut session = ready_session(&mut cdp, &out);

        session
            .handle_cdp(
                &mut cdp,
                &out,
                json!({
                    "method": "Target.detachedFromTarget",
                    "params": {"sessionId": "S1"},
                }),
            )
            .expect("detach without a target");
        cdp.sent.clear();

        session
            .handle_dropped_reply(&mut cdp)
            .expect("the lost reply");
        let retry = cdp.sent.last().cloned().expect("a second ask went out");
        assert_eq!(retry["method"], "Target.getTargets");
        assert_eq!(
            session.get_targets.as_ref().map(|ask| ask.attempts),
            Some(2)
        );
    }

    /// A failed load leaves the shell on an error page, whose origin is never
    /// the shell's. No desktop event may go into it, none may wait for it, and
    /// the compositor's reload still has to reach the engine — otherwise the
    /// shell is stranded on that page, because the reload is sent exactly once.
    #[test]
    fn a_reload_recovers_a_shell_showing_an_error_page() {
        let mut cdp = MockCdp::default();
        let out = MockOutbound::default();
        let mut session = ready_session(&mut cdp, &out);

        session
            .handle_cdp(
                &mut cdp,
                &out,
                json!({
                    "method": "Page.frameNavigated",
                    "params": {"frame": {"id": "main", "url": "chrome-error://chromewebdata/"}},
                }),
            )
            .expect("error page navigation");
        session
            .handle_cdp(&mut cdp, &out, json!({"method": "Page.loadEventFired"}))
            .expect("error page load");
        assert!(!session.ready, "an error page is not the shell document");
        assert!(!session.doc.guard.events_allowed());

        // Nothing of the desktop's goes into it, and nothing waits for it.
        cdp.sent.clear();
        session
            .handle_compositor_event(&mut cdp, r#"{"type":"secret.clipboard"}"#.into())
            .expect("dropped at the door");
        assert!(cdp.sent.is_empty());
        assert!(
            session.queued.is_empty(),
            "an error page is not a document to queue for"
        );

        // The reload is the way back, and it is not page data: the origin gate
        // must not hold it.
        session
            .handle_compositor_event(&mut cdp, r#"{"type":"shell.reload"}"#.into())
            .expect("reload");
        assert_eq!(
            cdp.methods(),
            ["Page.reload"],
            "refusing the reload strands the shell on the error page"
        );

        // The reloaded document is the shell's own again, and what queued
        // while it loaded reaches it.
        session
            .handle_cdp(&mut cdp, &out, frame_tree_msg("file:///shell/index.html"))
            .expect("frame tree");
        assert!(!session.ready, "a committed navigation is not a load");
        session
            .handle_compositor_event(&mut cdp, r#"{"type":"view.added"}"#.into())
            .expect("queued for the reloaded document");
        assert_eq!(session.queued.len(), 1);

        cdp.sent.clear();
        session
            .handle_cdp(&mut cdp, &out, json!({"method": "Page.loadEventFired"}))
            .expect("load");
        assert!(session.ready);
        assert_eq!(
            cdp.evaluated_expressions(),
            [viewport_ipc::js::dispatch(r#"{"type":"view.added"}"#)]
        );
    }

    /// The log a test can assert on: one buffer for the process, installed as
    /// the global subscriber the first time it is asked for. A `warn!` with no
    /// subscriber behind it is dropped, so the alternative is an assertion that
    /// cannot fail.
    fn captured_logs() -> &'static std::sync::Arc<std::sync::Mutex<Vec<u8>>> {
        static LOG: std::sync::OnceLock<std::sync::Arc<std::sync::Mutex<Vec<u8>>>> =
            std::sync::OnceLock::new();

        #[derive(Clone)]
        struct Sink(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

        impl std::io::Write for Sink {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.0.lock().expect("log buffer").extend_from_slice(buf);
                Ok(buf.len())
            }

            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Sink {
            type Writer = Sink;

            fn make_writer(&'a self) -> Self::Writer {
                self.clone()
            }
        }

        LOG.get_or_init(|| {
            let buffer = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
            let subscriber = tracing_subscriber::fmt()
                .with_writer(Sink(buffer.clone()))
                .with_ansi(false)
                .with_max_level(tracing::Level::WARN)
                .finish();
            tracing::subscriber::set_global_default(subscriber).expect("test log subscriber");
            buffer
        })
    }

    /// The bound on the pre-load queue must not be silent: when the page is
    /// slower than the desktop, the page is told what the wait cost it — once,
    /// when it takes what is left.
    #[test]
    fn shed_pre_load_events_are_counted_and_reported_once_on_load() {
        let logs = captured_logs();
        let mut cdp = MockCdp::default();
        let out = MockOutbound::default();
        let mut session = CdpSession::new();

        let shed = 3;
        for id in 0..crate::queue::DEFAULT_QUEUE_LIMIT + shed {
            session
                .handle_compositor_event(&mut cdp, format!(r#"{{"type":"view.added","id":{id}}}"#))
                .expect("queued before attach");
        }
        assert_eq!(session.queued.len(), crate::queue::DEFAULT_QUEUE_LIMIT);

        session
            .handle_cdp(&mut cdp, &out, json!({"result": {"sessionId": "S1"}}))
            .expect("attach");
        session
            .handle_cdp(&mut cdp, &out, frame_tree_msg("file:///shell/index.html"))
            .expect("frame tree");
        session
            .handle_cdp(&mut cdp, &out, main_context_msg(1))
            .expect("context");

        cdp.sent.clear();
        session
            .handle_cdp(&mut cdp, &out, json!({"method": "Page.loadEventFired"}))
            .expect("load");
        assert!(session.ready);
        assert_eq!(
            cdp.evaluated_expressions().len(),
            crate::queue::DEFAULT_QUEUE_LIMIT,
            "what is left in the queue reaches the page"
        );
        assert_eq!(
            session.queued.take_dropped(),
            0,
            "the report consumed the count instead of leaving it to be taken again"
        );

        let text = String::from_utf8_lossy(&logs.lock().expect("log buffer")).into_owned();
        assert!(
            text.contains("the page loaded after 3 queued compositor event(s) had been dropped"),
            "the shed events must be reported, got: {text:?}"
        );
    }
}
