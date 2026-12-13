// SPDX-License-Identifier: MIT
//
// Engine-neutral DevTools (CDP) session state machine and wire helpers shared
// by Chromium-family shell processes.

use anyhow::Result;
use serde_json::{json, Value};

use crate::{DocumentGuard, EventQueue};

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

/// Page-to-compositor sink driven by [`CdpSession`].
pub trait OutboundSink {
    fn send(&self, json: String);
}

impl OutboundSink for crate::Sender {
    fn send(&self, json: String) {
        crate::Sender::send(self, json);
    }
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
    /// One line per session when a message is refused, not one per message:
    /// a subframe that keeps trying must not become the log.
    warned_drop: bool,
    /// Attached CDP page session id, once `Target.attachToTarget` succeeds.
    session: Option<String>,
    /// Avoid attaching multiple times before the first attach reply returns.
    attaching: bool,
    /// Whether compositor events can be evaluated directly into the page.
    ready: bool,
    /// Compositor events waiting until the shell document is attached and loaded.
    queued: EventQueue,
    /// A reload that arrived before there was a session to send it to.
    pending_reload: bool,
    /// Set when a DevTools frame message was dropped: events wait until a
    /// fresh frame tree names the document again.
    waiting_for_url: bool,
    next_id: i64,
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

    /// Ask the browser to announce target creation events.
    pub fn start(&mut self, sink: &mut impl CdpSink) -> Result<()> {
        sink.send(&json!({
            "id": take(&mut self.next_id),
            "method": "Target.setDiscoverTargets",
            "params": {"discover": true},
        }))
    }

    /// Whether compositor events are being evaluated into a loaded page.
    pub fn is_ready(&self) -> bool {
        self.ready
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
        self.attaching = false;
        self.ready = false;
        self.waiting_for_url = true;
        self.doc.guard.forget_url();
        self.doc.gate.reload_requested();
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
                &mut self.next_id,
                sink,
                session,
                "Page.getFrameTree",
                json!({}),
            )?;
        }
        Ok(())
    }

    /// Forward or queue one compositor event JSON line for the shell document.
    pub fn handle_compositor_event(&mut self, sink: &mut impl CdpSink, json: String) -> Result<()> {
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
        if crate::is_reload(&json) {
            tracing::info!("reloading the shell");
            return self.trigger_reload(sink);
        }
        if self.waiting_for_url {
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

    /// Process one decoded CDP message from the browser.
    pub fn handle_cdp(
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
                self.trigger_reload(sink)?;
            } else {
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

        if message.get("method").and_then(Value::as_str) == Some("Page.loadEventFired") {
            self.doc.gate.load_event_fired();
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

    fn install_bridge(&mut self, sink: &mut impl CdpSink, session: &str) -> Result<()> {
        Self::call_session(&mut self.next_id, sink, session, "Page.enable", json!({}))?;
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
        Self::call_session(
            &mut self.next_id,
            sink,
            session,
            "Runtime.addBinding",
            json!({"name": viewport_ipc::js::BINDING}),
        )?;
        Self::call_session(
            &mut self.next_id,
            sink,
            session,
            "Page.addScriptToEvaluateOnNewDocument",
            json!({"source": viewport_ipc::js::BRIDGE_SHIM}),
        )?;
        Self::evaluate_session(
            &mut self.next_id,
            sink,
            session,
            viewport_ipc::js::BRIDGE_SHIM,
        )
    }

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

fn take(next_id: &mut i64) -> i64 {
    let id = *next_id;
    *next_id += 1;
    id
}

/// The session id in a reply to `Target.attachToTarget`.
pub fn attached_session(message: &Value) -> Option<String> {
    message
        .get("result")?
        .get("sessionId")?
        .as_str()
        .map(str::to_owned)
}

/// The target id of a page, from `Target.targetCreated` or `Target.getTargets`.
pub fn page_target(message: &Value) -> Option<String> {
    let info = message.get("params")?.get("targetInfo")?;
    if info.get("type")?.as_str()? != "page" {
        return None;
    }
    info.get("targetId")?.as_str().map(str::to_owned)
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
            ]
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
        assert!(session.warned_drop);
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
    }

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
}
