// SPDX-License-Identifier: MIT
//
// The shell, out of process, rendered by an embedded Servo.
//
// Servo was the original plan for this rewrite, and for a long time the entry
// in `docs/shell-backends.md` said "refused" for one reason: Servo is not a
// package. It is an rlib in a language with no stable ABI, so embedding it
// means compiling the engine, and nothing about that gets cheaper by being put
// off. This crate pays that bill exactly once and confines it:
//
// * It is outside the tree's workspace, with a lock file of its own. Nothing
//   the compositor builds, nothing the pre-commit hook runs and nothing CI
//   does reaches this manifest — `cargo test --workspace` cannot compile Servo
//   by accident, which is the failure mode worth designing against.
//
// * It links the engine into a shell *process*, not into the compositor.
//   `viewport-shell-servoshell` is the same engine without the build at all,
//   driven as a browser; that one is a workspace member because it links
//   nothing. Between them they are what `cef` and `chromium` are for Blink.
//
// What is here and what is Servo's:
//
// * **Pixels.** A winit window, a `WindowRenderingContext` over its raw
//   handles, and `WebView::paint` into it. The window is an ordinary Wayland
//   client on the connection the compositor made and handed over — winit takes
//   `WAYLAND_SOCKET` the same way libwayland does — so the desktop is drawn,
//   placed and paced exactly as the WebKitGTK backend's is. See
//   `crates/viewport/src/shell_client.rs`.
//
// * **Input.** winit events translated into `InputEvent`s. The keyboard
//   conversion here is deliberately small: the compositor owns every shortcut
//   and the shell's pages read `event.key`, not `event.code`, so characters
//   and a table of named keys are what is needed and `Code` stays
//   `Unidentified`. Servo's own port has the full 600-line table if that ever
//   stops being true (`ports/servoshell/desktop/keyutils.rs`).
//
// * **The bridge.** Servo has no `window.webkit.messageHandlers`, so both
//   directions are built from the web platform. Inbound is
//   `WebView::evaluate_javascript` delivering the same
//   `CustomEvent('viewport')` every other backend delivers. Outbound is a
//   `fetch` at a host that does not exist, intercepted by
//   `WebViewDelegate::load_web_resource` before it reaches the network — which
//   is a real embedder API rather than a console-message or dialog hack, and
//   costs the page nothing: `mode: 'no-cors'` needs no preflight and the reply
//   is discarded. `viewport_ipc::js::BRIDGE_SHIM` wraps the sender in the name
//   `data/shell/state.js` calls, so the shell's own JavaScript needs no edit.
//
// The one thing this backend does not do is show what is behind it:
// `WindowRenderingContext` asks surfman for the window's own configuration,
// which has no alpha, so a wallpaper terminal under the page would be
// invisible. `crates/viewport/src/shell_backend.rs` is where that is decided.

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::rc::{Rc, Weak};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver};

use anyhow::{anyhow, Context as _, Result};
use euclid::Scale;
use servo::{
    Code, DeviceIndependentPixel, DevicePixel, DevicePoint, InputEvent, Key, KeyState,
    KeyboardEvent, LoadStatus, Location, Modifiers, MouseButton, MouseButtonAction,
    MouseButtonEvent, MouseMoveEvent, NamedKey, RenderingContext, Servo, ServoBuilder,
    UserContentManager, UserScript, WebResourceLoad, WebResourceResponse, WebView, WebViewBuilder,
    WebViewDelegate, WheelDelta, WheelEvent, WheelMode, WindowRenderingContext,
};
use url::Url;
use viewport_shell_bridge::{Line, Options};
use winit::application::ApplicationHandler;
use winit::event::{ElementState, MouseScrollDelta, WindowEvent};
use winit::event_loop::{ActiveEventLoop, EventLoop, EventLoopProxy};
use winit::keyboard::{Key as WinitKey, KeyLocation, ModifiersState, NamedKey as WinitNamedKey};
use winit::platform::wayland::WindowAttributesExtWayland as _;
use winit::raw_window_handle::{HasDisplayHandle as _, HasWindowHandle as _};
use winit::window::Window;

/// The host the page's outbound messages are addressed to.
///
/// `.invalid` is reserved by RFC 2606 and resolves nowhere, which is the point:
/// if the interception below ever stops happening, the messages fail loudly
/// against a name that cannot be someone else's server.
const BRIDGE_HOST: &str = "viewport-ipc.invalid";

/// The `app_id` the window carries.
///
/// Not how the compositor identifies the shell — that is the connection it
/// made and handed to this process, which no other client can claim. This is
/// for a taskbar, a screen reader, a log.
const APP_ID: &str = "dev.viewport.shell";

/// How many compositor events the reader thread may hand over undelivered.
///
/// The reader must never block — the compositor drops a shell that stops
/// reading — and the event loop can be busy with a slow relayout, so past this
/// the overflow is dropped rather than queued for ever.
const INBOUND_LIMIT: usize = 512;

/// A line's worth of winit scroll, in pixels. Servo's own port uses these.
const LINE_HEIGHT: f32 = 38.0;
const LINE_WIDTH: f32 = 38.0;

/// Hand one line to the event loop, without blocking on an ordinary event.
///
/// The reader cannot block on a message — a compositor that sees one stop
/// reading drops the whole shell — so a full queue drops it. `Line::Closed` is
/// not one of a run of events: it is the session ending, and it is exactly
/// when the queue is full (an event loop wedged in a relayout, the case the
/// bound exists for) that losing it would leave a live window on a dead
/// socket. The socket is closed by then, so waiting for a slot outlasts
/// nothing. `shell.reload` is the one event with the same status: the
/// compositor is waiting for the page to come back, and the queue is fullest
/// while the loop is busy with the layout or reload that asked for it.
fn forward_line(tx: &mpsc::SyncSender<Line>, line: Line) -> bool {
    match line {
        Line::Closed => tx.send(Line::Closed).is_ok(),
        Line::Event(json) if viewport_shell_bridge::is_reload(&json) => {
            tx.send(Line::Event(json)).is_ok()
        }
        line => tx.try_send(line).is_ok(),
    }
}

/// Set once a full inbound queue episode has warned, cleared when a line gets
/// through again.
///
/// The reader callback runs per dropped line: a wedged event loop behind a
/// busy desktop keeps the queue full and used to emit one warning per event,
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

fn main() -> Result<()> {
    viewport_shell_bridge::init_tracing();

    // Before anything fetches. Servo leaves the choice of provider to the
    // embedder, and without one every https load fails at the handshake with
    // an error that does not mention rustls.
    rustls::crypto::aws_lc_rs::default_provider()
        .install_default()
        .map_err(|_| anyhow!("a crypto provider was already installed"))?;

    let args: Vec<String> = std::env::args().collect();
    let options = Options::parse_checked(&args)?;
    let url = Url::parse(&options.url).with_context(|| format!("{} is not a url", options.url))?;

    let event_loop = EventLoop::<Wake>::with_user_event()
        .build()
        .context("starting an event loop")?;
    let proxy = event_loop.create_proxy();

    // The compositor first, so that a page which loads immediately does not
    // send its first message into a socket nobody has opened. Bounded: the
    // reader thread must not block, and an event loop busy with a relayout
    // must not let it grow this for the life of the session.
    let (tx, lines) = mpsc::sync_channel(INBOUND_LIMIT);
    let out = {
        let proxy = proxy.clone();
        viewport_shell_bridge::connect(&options.socket, move |line| {
            if forward_line(&tx, line) {
                note_queue_drained(&QUEUE_FULL_WARNED);
                // The event loop is asleep until something wakes it, and a
                // layout event that arrives on a quiet desktop is exactly the
                // case that matters.
                let _ = proxy.send_event(Wake::Compositor);
            } else if warn_queue_full(&QUEUE_FULL_WARNED) {
                tracing::warn!("the shell's incoming queue is full; dropping a message");
            }
        })?
    };

    let mut app = App::Starting(Box::new(Starting {
        url,
        out,
        lines,
        waker: Waker(proxy),
        inspector: options.inspector,
        pending: VecDeque::new(),
    }));
    event_loop.run_app(&mut app).context("the event loop")?;
    // The loop has ended. Release the view before the process winds down so
    // the `Rc<Shell>` delegate it holds does not keep the shell — and the
    // view — alive past the session it was drawing.
    app.shutdown();
    // A shell that could not start exits with its error (status 1) rather
    // than `Ok(())`: the compositor reads the status to tell a shell that
    // came up and finished from one that never started at all.
    match app {
        App::Failed(error) => Err(error),
        _ => Ok(()),
    }
}

/// Why the event loop was woken.
#[derive(Debug)]
enum Wake {
    /// Servo has work to do.
    Servo,
    /// The compositor said something.
    Compositor,
}

/// What the page the shell loaded is doing, as the delegate hears it.
///
/// Two facts and the answer they give, mirroring the load gate the chromium
/// and CEF backends keep: which origin the document is on now, and whether
/// it has loaded. Every other backend re-checks the origin policy before
/// evaluating an event into the page, so that a document that navigated or
/// was redirected away is not handed the desktop's clipboard, notifications
/// or session state; this one evaluated whatever was queued with no check at
/// all, and Servo's `notify_url_changed` is the hook that makes the same
/// guard possible here.
#[derive(Default)]
struct PageState {
    /// The URL the delegate last heard about. `None` until the first
    /// `notify_url_changed`, which for a webview built with a URL arrives at
    /// or before the first load.
    url: Option<String>,
    /// Whether the current document has loaded to `Complete`.
    loaded: bool,
}

impl PageState {
    /// Whether the document showing is on an origin the bridge may speak to.
    ///
    /// `None` — nothing heard yet — is the moment before the first load: the
    /// URL the webview was built with already passed the policy, so messages
    /// from it are fine.
    fn origin_allowed(&self) -> bool {
        match self.url.as_deref() {
            Some(url) => viewport_ipc::js::shell_url_allowed(url),
            None => true,
        }
    }

    /// Whether compositor events may be evaluated into the page right now.
    ///
    /// Two facts and their conjunction, the same gate the chromium and CEF
    /// backends keep: the document has loaded — the listener the events are
    /// dispatched to exists only then — and the URL it is on passes the
    /// origin policy, so a document that navigated away is not handed the
    /// desktop's clipboard, notifications or session state.
    fn events_allowed(&self) -> bool {
        self.loaded && self.origin_allowed()
    }

    /// Fold a main-frame URL change in.
    ///
    /// Only the URL moves; `loaded` belongs to the load status. Clearing
    /// `loaded` here wedged the page on every same-document navigation: a
    /// `#fragment` change and `history.pushState` both arrive through
    /// `notify_url_changed` (they are history changes), neither reports a
    /// load status, and `LoadStatus::Complete` never re-fires for one — so
    /// `loaded` stayed false and every event was refused for the rest of the
    /// session. A real cross-document navigation reports `LoadStatus::Started`
    /// before `Complete`, which is what closes the gate while the new
    /// document loads; an origin that left the policy is refused by
    /// `origin_allowed` at once, whatever the load state.
    fn note_url(&mut self, url: &str) {
        self.url = Some(url.to_owned());
    }

    /// Fold a load status change in: only `Complete` opens the event path.
    fn note_load_status(&mut self, complete: bool) {
        self.loaded = complete;
    }

    /// The compositor's `shell.reload` has been passed on to the engine.
    ///
    /// `WebView::reload` sets Servo's internal load status to `Started`
    /// without notifying the delegate, so the status callback alone does not
    /// close the gate at the moment a reload starts: until the replacement
    /// document reports `Complete`, nothing may be evaluated into the one
    /// being thrown away.
    fn note_reload(&mut self) {
        self.loaded = false;
    }
}

/// Servo's handle on the event loop.
#[derive(Clone)]
struct Waker(EventLoopProxy<Wake>);

impl servo::EventLoopWaker for Waker {
    fn clone_box(&self) -> Box<dyn servo::EventLoopWaker> {
        Box::new(self.clone())
    }

    fn wake(&self) {
        if let Err(e) = self.0.send_event(Wake::Servo) {
            tracing::warn!("the event loop is gone: {e}");
        }
    }
}

/// Everything the shell needs before there is a window to hang it on.
struct Starting {
    url: Url,
    out: viewport_shell_bridge::Sender,
    lines: Receiver<Line>,
    waker: Waker,
    inspector: bool,
    /// Events that arrived while the shell had no window yet, in arrival
    /// order. See [`take_available_lines`].
    pending: VecDeque<String>,
}

impl Starting {
    /// Take every line the compositor has sent so far without blocking.
    ///
    /// The socket reader is live before `resumed` has built the engine, and a
    /// compositor can talk before there is a window — a layout, a reload, or
    /// the end of the session. A closed socket means there is nothing left to
    /// start a shell for; any event is *kept* for the page in arrival order.
    /// What this replaces read one line with `try_recv` and threw it away when
    /// it was an event: the event that woke the loop was the one event the
    /// page never got, and the rest of the lines sat unread until something
    /// else woke the loop — which for a `Line::Closed` never came.
    ///
    /// Returns `true` when the compositor closed the socket and the shell
    /// should stop rather than start.
    fn collect(&mut self) -> bool {
        take_available_lines(&self.lines, &mut self.pending)
    }
}

/// Take every line the compositor has sent so far without blocking, keeping
/// event lines in `pending` in arrival order.
///
/// Returns `true` if a `Line::Closed` was among them: there is nothing left
/// to start a shell for.
fn take_available_lines(lines: &Receiver<Line>, pending: &mut VecDeque<String>) -> bool {
    loop {
        match lines.try_recv() {
            Ok(Line::Closed) => return true,
            Ok(Line::Event(json)) => pending.push_back(json),
            Err(_) => return false,
        }
    }
}

enum App {
    Starting(Box<Starting>),
    Running(Rc<Shell>),
    /// Starting the shell failed. The event loop has been asked to exit; this
    /// is what `main` returns, so a shell that could not come up exits with an
    /// error status instead of `Ok(())` — the compositor reads the status to
    /// tell a shell that came up from one that never did.
    Failed(anyhow::Error),
}

impl App {
    /// Release the shell's view before the process winds down.
    ///
    /// The `WebView` holds an `Rc<Shell>` delegate and `Shell` holds the
    /// `WebView`, so while both exist neither is ever dropped: dropping `App`
    /// would drop one half of the cycle and the other half would keep the
    /// engine, the window and its buffers alive for as long as the process
    /// lasts. Clearing the slot drops the view — and with it its delegate
    /// handle — while the `Rc<Shell>` in `App::Running` is still alive, so
    /// the shell is released as well once the loop's handle goes.
    fn shutdown(&mut self) {
        if let App::Running(shell) = self {
            shell.webview.borrow_mut().take();
        }
    }
}

/// The shell, once there is a window.
struct Shell {
    window: Window,
    servo: Servo,
    rendering_context: Rc<WindowRenderingContext>,
    /// Set from `resumed`, and cleared by [`App::shutdown`] when the loop ends.
    webview: RefCell<Option<WebView>>,
    out: viewport_shell_bridge::Sender,
    lines: Receiver<Line>,
    /// Compositor events that arrived before the page could take them, in
    /// arrival order. Bounded in messages and bytes, shedding the oldest past
    /// the bound and counting what it shed. See [`Shell::deliver`].
    queue: RefCell<viewport_shell_bridge::EventQueue>,
    /// Whether a drain pass is handing queued events to the page. See
    /// [`drain_queue`].
    drain: Drain,
    /// A weak handle to this shell, for the callbacks the drain leaves behind.
    ///
    /// Weak rather than strong on purpose: the `WebView` already holds an
    /// `Rc<Shell>` delegate, and a pending evaluate callback holding another
    /// strong handle would be one more cycle [`App::shutdown`] would have to
    /// break.
    me: Weak<Shell>,
    /// The per-run secret every outbound message must carry.
    ///
    /// The injected script embeds it in the `Accept` header of every request
    /// to the bridge host, and `load_web_resource` refuses anything without
    /// it. A page cannot read it out of the script's closure, so another local
    /// process — or a frame whose script did not install the bridge — cannot
    /// forge a message.
    bridge_token: String,
    /// Whether a tokenless bridge request has already been logged.
    warned_bad_token: Cell<bool>,
    /// Where the pointer is, because winit reports a button press without one
    /// and Servo wants a point on every mouse event.
    pointer: Cell<DevicePoint>,
    /// Which modifiers are held, for the same reason.
    modifiers: Cell<ModifiersState>,
    /// What the page is doing, as the delegate hears it. See [`PageState`].
    page: RefCell<PageState>,
}

impl ApplicationHandler<Wake> for App {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        let App::Starting(starting) = self else {
            // Wayland sends this once. A second one would mean rebuilding the
            // engine under a page that is already running.
            return;
        };

        match start(event_loop, starting) {
            Ok(shell) => {
                *self = App::Running(shell);
                // The socket reader has been live since before `resumed`, and
                // any wake its lines sent while the app was still `Starting`
                // has already been answered (and could not be acted on). Run
                // the queue once here so those lines — a layout, a reload, the
                // end of the session — are not left sitting in the channel
                // until something else happens to wake the loop.
                if let App::Running(shell) = self {
                    if !shell.drain_compositor() {
                        tracing::info!("the compositor closed the socket; stopping");
                        event_loop.exit();
                    }
                }
            }
            Err(e) => {
                tracing::error!("the shell could not start: {e:#}");
                event_loop.exit();
                // Kept, not dropped: `main` returns this as the process's
                // error, so a shell that could not start exits non-zero
                // instead of reporting a clean finish.
                *self = App::Failed(e);
            }
        }
    }

    fn user_event(&mut self, event_loop: &ActiveEventLoop, event: Wake) {
        let App::Running(shell) = self else {
            // Arrived while the window was still coming up: the socket reader
            // is live before `resumed` has built the shell, and a compositor
            // that talks fast — or one that closes the socket because it is
            // exiting — says its first word in exactly this window.
            // `Starting::collect` keeps every event line for the page and
            // reports a close; the old code read one line with `try_recv` and
            // discarded it when it was an event, and discarded the wake with
            // it — so the queued lines sat unread until the *next* compositor
            // event, which for a `Line::Closed` never came.
            if let App::Starting(starting) = self {
                if starting.collect() {
                    tracing::info!("the compositor closed the socket; stopping");
                    event_loop.exit();
                }
            }
            return;
        };
        if matches!(event, Wake::Compositor) && !shell.drain_compositor() {
            tracing::info!("the compositor closed the socket; stopping");
            event_loop.exit();
            return;
        }
        shell.servo.spin_event_loop();
    }

    fn window_event(
        &mut self,
        event_loop: &ActiveEventLoop,
        _: winit::window::WindowId,
        event: WindowEvent,
    ) {
        let App::Running(shell) = self else {
            return;
        };
        shell.servo.spin_event_loop();

        match event {
            WindowEvent::CloseRequested => event_loop.exit(),
            WindowEvent::RedrawRequested => shell.present(),
            WindowEvent::Resized(size) => {
                // Both, and in this order: the context owns the surface Servo
                // draws into and the webview owns what it lays out at. A
                // compositor configure that reached only one of them is a
                // desktop laid out for the last size and painted at this one.
                shell.rendering_context.resize(size);
                if let Some(webview) = shell.webview.borrow().as_ref() {
                    webview.resize(size);
                }
            }
            WindowEvent::ScaleFactorChanged { scale_factor, .. } => {
                if let Some(webview) = shell.webview.borrow().as_ref() {
                    webview.set_hidpi_scale_factor(euclid_scale(scale_factor as f32));
                }
            }
            other => shell.input(other),
        }
    }
}

fn start(event_loop: &ActiveEventLoop, starting: &mut Starting) -> Result<Rc<Shell>> {
    let attributes = Window::default_attributes()
        .with_title("Viewport")
        // Wayland's `app_id`, which winit calls the general name.
        .with_name(APP_ID, "");
    let window = event_loop
        .create_window(attributes)
        .context("creating the shell window")?;

    let rendering_context = Rc::new(
        WindowRenderingContext::new(
            event_loop.display_handle().context("the display handle")?,
            window.window_handle().context("the window handle")?,
            window.inner_size(),
        )
        .map_err(|e| anyhow!("no rendering context for the shell window: {e:?}"))?,
    );
    rendering_context
        .make_current()
        .map_err(|e| anyhow!("making the shell's context current: {e:?}"))?;

    let servo = ServoBuilder::default()
        .event_loop_waker(Box::new(starting.waker.clone()))
        .build();
    servo.setup_logging();

    // A secret for this run, injected into the page with the bridge script
    // and required on every message that comes back.
    let bridge_token = viewport_shell_bridge::random_hex(16)?;

    // Injected before the page's own scripts, which is what makes the bridge
    // exist by the time `data/shell/state.js` looks for it.
    let user_content = Rc::new(UserContentManager::new(&servo));
    user_content.add_script(Rc::new(UserScript::new(bridge_script(&bridge_token), None)));

    // Everything the compositor said while the window was coming up is owed
    // to the page: the events that arrived before `resumed` (kept by
    // `Starting::collect`) wait in the same bounded queue as anything that
    // arrives while the page loads, and the page's first
    // `LoadStatus::Complete` hands them over in arrival order.
    let mut queue = viewport_shell_bridge::EventQueue::with_default_limit();
    for json in std::mem::take(&mut starting.pending) {
        queue.push(json);
    }

    let shell = Rc::new_cyclic(|me| Shell {
        window,
        servo,
        rendering_context: rendering_context.clone(),
        webview: RefCell::new(None),
        out: starting.out.clone(),
        lines: std::mem::replace(&mut starting.lines, mpsc::channel().1),
        queue: RefCell::new(queue),
        drain: Drain::default(),
        me: me.clone(),
        bridge_token,
        warned_bad_token: Cell::new(false),
        pointer: Cell::new(DevicePoint::new(0.0, 0.0)),
        modifiers: Cell::new(ModifiersState::empty()),
        page: RefCell::new(PageState::default()),
    });

    let webview = WebViewBuilder::new(&shell.servo, rendering_context)
        .url(starting.url.clone())
        .hidpi_scale_factor(euclid_scale(shell.window.scale_factor() as f32))
        .user_content_manager(user_content)
        .delegate(shell.clone())
        .build();
    webview.focus();
    webview.show();
    *shell.webview.borrow_mut() = Some(webview);

    if starting.inspector {
        // Servo's inspector is its devtools server, which is a port rather
        // than a pipe and so is only ever opened when asked for.
        tracing::info!("--inspector: start servo with `--devtools` to attach; this build has no in-process inspector");
    }

    tracing::info!("shell: servo is up on {}", starting.url);
    Ok(shell)
}

impl Shell {
    /// Paint the page and put it on the screen.
    fn present(&self) {
        if let Some(webview) = self.webview.borrow().as_ref() {
            webview.paint();
            self.rendering_context.present();
        }
    }

    /// Deliver everything the compositor has said. False once it has stopped.
    fn drain_compositor(&self) -> bool {
        while let Ok(line) = self.lines.try_recv() {
            match line {
                Line::Closed => return false,
                Line::Event(json) => {
                    let Some(webview) = self.webview.borrow().clone() else {
                        continue;
                    };
                    if viewport_shell_bridge::is_reload(&json) {
                        tracing::info!("reloading the shell");
                        // The document being thrown away is not one events go
                        // to any more: close the gate before the reload starts
                        // so nothing arriving while it loads is evaluated into
                        // the old one. The reloaded page's own
                        // `LoadStatus::Complete` opens it again.
                        self.page.borrow_mut().note_reload();
                        webview.reload();
                        continue;
                    }
                    self.deliver(&webview, json);
                }
            }
        }
        true
    }

    /// Hand one compositor event to the page if it can take it, or queue it.
    ///
    /// A document that left the allowed shell origin is not handed events and
    /// does not queue them behind itself: what it missed while it was
    /// somewhere else is not state it has any use for, and the next `config`
    /// on any change re-establishes what the page actually draws from (the
    /// same decision the chromium and CEF gates make). A document that is
    /// merely still loading — the first load, a reload — is owed the events
    /// that arrive meanwhile: they wait in the bounded queue in arrival order
    /// and are drained when the page reports `LoadStatus::Complete` (see
    /// [`drain_queue`]). A loaded, allowed page takes the event directly —
    /// unless a drain pass is still in flight or older events are still
    /// queued, in which case this one joins the back of the queue rather than
    /// overtaking them. What used to happen here was every event being dropped
    /// on the floor whenever the page was not ready yet, which is the whole
    /// startup window of the compositor.
    fn deliver(&self, webview: &WebView, json: String) {
        if !self.page.borrow().origin_allowed() {
            static DROP_WARNED: std::sync::atomic::AtomicBool =
                std::sync::atomic::AtomicBool::new(false);
            if !DROP_WARNED.swap(true, std::sync::atomic::Ordering::Relaxed) {
                tracing::warn!(
                    "dropping a compositor event: the page is not a loaded \
                     file:/loopback shell; set {}=1 to allow a remote shell",
                    viewport_ipc::js::ALLOW_REMOTE_SHELL_ENV
                );
            }
            return;
        }
        let loaded = self.page.borrow().loaded;
        let mut queue = self.queue.borrow_mut();
        if live_must_queue(loaded, self.drain.is_active(), queue.is_empty()) {
            queue.push(json);
            return;
        }
        drop(queue);
        self.evaluate(webview, &json);
    }

    /// Evaluate one compositor event into the page, logging a refusal.
    fn evaluate(&self, webview: &WebView, json: &str) {
        // The same script every other backend evaluates, built by the same
        // function, so a message that reaches the page here is the message
        // that reaches it there.
        webview.evaluate_javascript(viewport_ipc::js::dispatch(json), |result| {
            if let Err(e) = result {
                tracing::warn!("the page refused an event: {e:?}");
            }
        });
    }

    /// One winit event, as far as Servo is concerned.
    fn input(&self, event: WindowEvent) {
        let Some(webview) = self.webview.borrow().clone() else {
            return;
        };
        match event {
            WindowEvent::CursorMoved { position, .. } => {
                let point = DevicePoint::new(position.x as f32, position.y as f32);
                self.pointer.set(point);
                webview
                    .notify_input_event(InputEvent::MouseMove(MouseMoveEvent::new(point.into())));
            }
            WindowEvent::MouseInput { state, button, .. } => {
                let action = match state {
                    ElementState::Pressed => MouseButtonAction::Down,
                    ElementState::Released => MouseButtonAction::Up,
                };
                webview.notify_input_event(InputEvent::MouseButton(MouseButtonEvent::new(
                    action,
                    mouse_button(button),
                    self.pointer.get().into(),
                )));
            }
            WindowEvent::MouseWheel { delta, .. } => {
                let (x, y) = match delta {
                    // Reported in pixels either way: a line is a unit only the
                    // toolkit knows the size of, and Servo scrolls by pixels.
                    MouseScrollDelta::LineDelta(x, y) => {
                        ((x * LINE_WIDTH) as f64, (y * LINE_HEIGHT) as f64)
                    }
                    MouseScrollDelta::PixelDelta(delta) => (delta.x, delta.y),
                };
                webview.notify_input_event(InputEvent::Wheel(WheelEvent::new(
                    WheelDelta {
                        x,
                        y,
                        z: 0.0,
                        mode: WheelMode::DeltaPixel,
                    },
                    self.pointer.get().into(),
                )));
            }
            WindowEvent::ModifiersChanged(modifiers) => self.modifiers.set(modifiers.state()),
            WindowEvent::KeyboardInput { event, .. } => {
                webview.notify_input_event(InputEvent::Keyboard(keyboard_event(
                    &event,
                    self.modifiers.get(),
                )));
            }
            _ => {}
        }
    }
}

/// Whether a drain pass is handing queued events to the page, and whether a
/// load completed while it was.
///
/// A pass is a chain of asynchronous deliveries: `evaluate_javascript` answers
/// after it returns, so between steps the pass exists only as a pending
/// callback and nothing about the queue says one is running. A second
/// `LoadStatus::Complete` in that window — a reload's — must not start a
/// second pass: two passes interleave, each popping the next event, and the
/// document is handed the queue out of order. Claiming the pass here makes it
/// single-flight, and a completion the claim turned away is remembered in
/// `again` for the pass's own ending to honour.
#[derive(Default)]
struct Drain {
    /// A pass is between its first delivery and its ending.
    active: Cell<bool>,
    /// A load completed while `active` was set.
    again: Cell<bool>,
}

impl Drain {
    /// Whether a pass is handing the queue over right now.
    ///
    /// True from the claim until the pass ends — including while a delivery
    /// waits for the document's answer, which is exactly when a live event
    /// must queue behind it rather than overtake the event in flight.
    fn is_active(&self) -> bool {
        self.active.get()
    }

    /// Claim the pass for a new drain, answering whether it was claimed.
    fn claim(&self) -> bool {
        if self.active.replace(true) {
            self.again.set(true);
            false
        } else {
            true
        }
    }

    /// End the pass, answering whether a turned-away completion is waiting for
    /// a new one to start.
    fn finish(&self) -> bool {
        self.active.set(false);
        self.again.replace(false)
    }
}

/// Whether a live compositor event has to join the queue instead of going
/// straight into the page: the page is not loaded, a drain pass is still
/// handing queued events over, or older events are still waiting.
///
/// A drain pass is a chain of asynchronous deliveries, so `loaded` is already
/// true for the document that completed while the pass in flight has not
/// finished — and the queue can even be empty between popping the last event
/// and its answer arriving. Evaluating a live event in that window overtakes
/// the event the page has not answered for yet (and inverts arrival order if
/// that event is refused and requeued). GTK fixed the same hole with
/// `Drain::is_active()` in `deliver_live`.
fn live_must_queue(loaded: bool, drain_active: bool, queue_empty: bool) -> bool {
    !loaded || drain_active || !queue_empty
}

/// Hand the page the events that queued while it could not take them.
///
/// One at a time, oldest first, and the next only once the page has answered
/// for the one before: `evaluate_javascript` answers asynchronously, so
/// draining the queue up front would hand over events that a document going
/// away under a reload — or crashing — never received, with no way to tell
/// which. A refused delivery puts its event back at the front and stops; the
/// rest stay behind it in arrival order for the document that loads next.
///
/// Called when the page reports `LoadStatus::Complete` on an allowed origin:
/// that is the one moment the document's listener exists and the event path
/// is open again.
fn drain_queue(shell: Rc<Shell>, webview: WebView) {
    if !shell.drain.claim() {
        // A pass is already in flight; the completion is remembered in
        // `again` and the pass's own ending restarts against this document.
        return;
    }
    drain_step(shell, webview);
}

/// One step of the claimed pass: hand over the oldest queued event, or end
/// the pass if there is none left — or if the page is no longer one events go
/// to, which leaves the queue in arrival order for the document that loads
/// next.
fn drain_step(shell: Rc<Shell>, webview: WebView) {
    let next = if shell.page.borrow().events_allowed() {
        shell.queue.borrow_mut().pop()
    } else {
        None
    };
    let Some(json) = next else {
        if shell.drain.finish() {
            // A load completed while this pass ran and the page is that
            // document now: restart against it rather than leave the backlog
            // queued behind it while live events are handed over directly.
            drain_queue(shell, webview);
        }
        return;
    };
    let undelivered = json.clone();
    let next_shell = shell.clone();
    let next_webview = webview.clone();
    webview.evaluate_javascript(viewport_ipc::js::dispatch(&json), move |result| {
        match result {
            Ok(_) => drain_step(next_shell, next_webview),
            Err(error) => {
                tracing::warn!("the page refused a queued event: {error:?}");
                next_shell.queue.borrow_mut().requeue(undelivered);
                if next_shell.drain.finish() {
                    // A load completed during this pass and the document that
                    // refused the event is gone. Restarting hands the
                    // requeued event — it arrived first — to the document
                    // that loaded, ahead of everything queued behind it.
                    drain_queue(next_shell, next_webview);
                }
            }
        }
    });
}

impl WebViewDelegate for Shell {
    fn notify_new_frame_ready(&self, _webview: WebView) {
        self.window.request_redraw();
    }

    /// Where the document is now.
    ///
    /// Every navigation — including the load of the URL the webview was built
    /// with — arrives here, and so does a same-document change: a `#fragment`
    /// navigation and `history.pushState` are history changes, which is what
    /// this callback is driven from. Only the URL is recorded; see
    /// [`PageState::note_url`] for why the load state is not touched here.
    fn notify_url_changed(&self, _webview: WebView, url: Url) {
        self.page.borrow_mut().note_url(&url.to_string());
    }

    /// The load reaching `Complete` is the one thing that opens the event
    /// path again, the same signal the chromium and CEF gates wait on — and
    /// the moment the events that queued while the page loaded are handed
    /// over, in arrival order.
    fn notify_load_status_changed(&self, webview: WebView, status: LoadStatus) {
        self.page
            .borrow_mut()
            .note_load_status(status == LoadStatus::Complete);
        if status != LoadStatus::Complete {
            return;
        }
        if !self.page.borrow().origin_allowed() {
            // The document that finished loading is not the shell: whatever
            // queued while it loaded is not its to receive, and keeping it
            // would put the desktop's events in the next page's path out of
            // order. Shed the queue the way the CDP gates do.
            let mut queue = self.queue.borrow_mut();
            let discarded = queue.len().saturating_add(queue.take_dropped());
            queue.clear();
            if discarded > 0 {
                tracing::warn!(
                    "dropping {discarded} queued compositor event(s): the shell left the allowed origin"
                );
            }
            return;
        }
        // Said here rather than per drop: a busy desktop behind a page that
        // never loads sheds hundreds of events a second, and each line would
        // be the same line.
        let dropped = self.queue.borrow_mut().take_dropped();
        if dropped > 0 {
            tracing::warn!(
                "the page loaded after {dropped} queued compositor event(s) had been dropped"
            );
        }
        if let Some(shell) = self.me.upgrade() {
            drain_queue(shell, webview);
        }
    }

    /// The outbound half of the bridge.
    ///
    /// Every resource the page loads passes through here, so the first thing
    /// this does is decide the request is not ours and say nothing — a load
    /// that is not intercepted continues as normal.
    fn load_web_resource(&self, _webview: WebView, load: WebResourceLoad) {
        let url = load.request().url.clone();
        if url.host_str() != Some(BRIDGE_HOST) {
            return;
        }
        // The document the request is coming from has to be one the bridge
        // may speak for. The injected script checks its own origin before it
        // installs anything, and the token is the secret — but a document
        // that navigated away from the allowed shell origin has no business
        // forwarding to the compositor even if it holds a token. The load
        // does not say which frame or document issued it, so the main frame's
        // document is what is checked.
        if !self.page.borrow().origin_allowed() {
            load.intercept(WebResourceResponse::new(url)).finish();
            return;
        }
        // Every valid sender carries this run's token in the `Accept` header:
        // a CORS-safelisted header, so the page's `no-cors` fetch keeps it,
        // and not a query parameter, where a Resource Timing entry — or a log
        // line quoting the URL — would expose the session's secret. A request
        // without it is answered but not forwarded, because it did not come
        // from the bridge script this process injected. The origin/top-frame
        // check also lives in that script for the reason above: the page is
        // the only place that knows. This token is what makes the script's
        // check load-bearing rather than advisory.
        let token_ok = load
            .request()
            .headers
            .get("accept")
            .and_then(|value| value.to_str().ok())
            .and_then(accept_token)
            .is_some_and(|token| token == self.bridge_token);
        // `batch=1` says `m` is a line per message, which is what a frame's
        // worth of them is sent as. See `bridge_script`.
        let mut batched = false;
        let mut message: Option<String> = None;
        for (key, value) in url.query_pairs() {
            match key.as_ref() {
                "batch" => batched |= value == "1",
                "m" => {
                    if message.is_none() {
                        message = Some(value.into_owned());
                    }
                }
                _ => {}
            }
        }
        if !token_ok {
            if !self.warned_bad_token.replace(true) {
                // Without the URL: it carries the message text, and there is
                // nothing in it a refused request needs to have logged.
                tracing::warn!("dropping a bridge request without this session's token");
            }
            load.intercept(WebResourceResponse::new(url)).finish();
            return;
        }
        match message {
            Some(message) if batched => {
                for message in message.split('\n') {
                    self.out.send(message.to_owned());
                }
            }
            Some(message) => self.out.send(message),
            None => tracing::warn!("a bridge request carried no message"),
        }
        // Answered rather than cancelled: a cancelled fetch rejects, and the
        // page would log an error for every message it successfully sent.
        load.intercept(WebResourceResponse::new(url)).finish();
    }

    fn show_console_message(
        &self,
        _webview: WebView,
        _level: servo::ConsoleLogLevel,
        message: String,
    ) {
        // The shell's own diagnostics, in the compositor's log, where
        // `~/viewport.log` already has everything else about this session.
        tracing::info!("shell console: {message}");
    }

    fn notify_crashed(&self, _webview: WebView, reason: String, backtrace: Option<String>) {
        tracing::error!("the shell's engine crashed: {reason}");
        if let Some(backtrace) = backtrace {
            tracing::error!("{backtrace}");
        }
        // Exit rather than sit in front of a dead page. The compositor
        // restarts the shell five times in a minute and then leaves it down,
        // which is the same policy every out-of-process backend gets.
        std::process::exit(1);
    }
}

/// The `Accept` value prefix the page carries its session token after.
///
/// `Accept` because it is a CORS-safelisted request header: the fetch below is
/// `no-cors`, and a custom header would be stripped before this process ever
/// saw the request. A query parameter would be readable from a Resource Timing
/// entry (and from any log line quoting the URL), which is what the token
/// moved out of; the header carries it where only the intercepted request
/// does.
const TOKEN_HEADER: &str = "application/x-viewport-bridge; t=";

/// The session token out of a bridge request's `Accept` header, if it carries
/// one.
///
/// The script sends `application/x-viewport-bridge; t=<token>`; anything else
/// — a page's own `Accept`, a request from something else on the machine —
/// has no `t=` parameter and yields `None`.
fn accept_token(value: &str) -> Option<&str> {
    value
        .split(';')
        .map(str::trim)
        .find_map(|part| part.strip_prefix("t="))
}

/// The script that puts the compositor within reach of the page.
///
/// Three gates before it installs anything: it returns immediately in a
/// subframe, it refuses a document whose own origin is not a file: or
/// loopback origin, and every message it sends carries a token this run
/// generated. `__viewport_send` is defined first, because `BRIDGE_SHIM` looks
/// for it and gives up loudly if it is not there.
///
/// The origin check lives here rather than in `load_web_resource` because
/// `WebResourceLoad` carries the requested URL but not the frame or document
/// that asked for it. This script is the one place that knows both: it runs at
/// document start for every document, and the fetch it builds is refused by
/// the embedder unless it carries the token.
fn bridge_script(token: &str) -> String {
    let post = format!(
        r#"  function post(message, batched) {{
    /* Intercepted by the embedder before it reaches the network. `no-cors`
       so that no preflight is needed and no origin matters; the response is
       an empty 200 nobody reads. The session token travels in the Accept
       header — a CORS-safelisted header, so `no-cors` keeps it — rather than
       in the URL, where a Resource Timing entry or a log quoting the request
       would expose it. The message stays in the query: the intercepted
       request carries no body to read it from. */
    fetch('http://{BRIDGE_HOST}/send?m=' + encodeURIComponent(message) +
            (batched ? '&batch=1' : ''), {{
      mode: 'no-cors',
      headers: {{ Accept: '{TOKEN_HEADER}' + TOKEN }},
      cache: 'no-store',
      keepalive: true,
    }}).catch(function (e) {{
      console.error('viewport: the compositor bridge refused a message', e);
    }});
  }}
"#
    );
    viewport_ipc::js::bridge_script(token, "", &post, "")
}

fn mouse_button(button: winit::event::MouseButton) -> MouseButton {
    match button {
        // Servo renamed the enum's buttons to the DOM's names (b633eb1); the
        // old spellings stopped compiling here and this crate, being outside
        // the workspace, was the only place that noticed.
        winit::event::MouseButton::Left => MouseButton::Primary,
        winit::event::MouseButton::Right => MouseButton::Secondary,
        winit::event::MouseButton::Middle => MouseButton::Auxiliary,
        winit::event::MouseButton::Back => MouseButton::Back,
        winit::event::MouseButton::Forward => MouseButton::Forward,
        winit::event::MouseButton::Other(other) => MouseButton::Other(other),
    }
}

fn euclid_scale(factor: f32) -> Scale<f32, DeviceIndependentPixel, DevicePixel> {
    Scale::new(factor)
}

/// winit's idea of a key press, as `keyboard_types`'.
///
/// `Code` is left `Unidentified` on purpose: it is the physical key, the shell
/// does not read it, and filling it in is the 600-line table in Servo's own
/// port. See the header.
fn keyboard_event(event: &winit::event::KeyEvent, modifiers: ModifiersState) -> KeyboardEvent {
    let key = match &event.logical_key {
        WinitKey::Character(text) => Key::Character(text.to_string()),
        WinitKey::Named(WinitNamedKey::Space) => Key::Character(" ".to_owned()),
        WinitKey::Named(named) => Key::Named(named_key(*named)),
        WinitKey::Dead(_) | WinitKey::Unidentified(_) => Key::Named(NamedKey::Unidentified),
    };
    let state = match event.state {
        ElementState::Pressed => KeyState::Down,
        ElementState::Released => KeyState::Up,
    };
    let location = match event.location {
        KeyLocation::Standard => Location::Standard,
        KeyLocation::Left => Location::Left,
        KeyLocation::Right => Location::Right,
        KeyLocation::Numpad => Location::Numpad,
    };

    let mut held = Modifiers::empty();
    held.set(Modifiers::CONTROL, modifiers.control_key());
    held.set(Modifiers::SHIFT, modifiers.shift_key());
    held.set(Modifiers::ALT, modifiers.alt_key());
    held.set(Modifiers::META, modifiers.super_key());

    KeyboardEvent::new_without_event(
        state,
        key,
        Code::Unidentified,
        location,
        held,
        event.repeat,
        false,
    )
}

/// The named keys a page can act on. Everything else is `Unidentified`.
fn named_key(named: WinitNamedKey) -> NamedKey {
    match named {
        WinitNamedKey::Enter => NamedKey::Enter,
        WinitNamedKey::Tab => NamedKey::Tab,
        WinitNamedKey::Escape => NamedKey::Escape,
        WinitNamedKey::Backspace => NamedKey::Backspace,
        WinitNamedKey::Delete => NamedKey::Delete,
        WinitNamedKey::Insert => NamedKey::Insert,
        WinitNamedKey::Home => NamedKey::Home,
        WinitNamedKey::End => NamedKey::End,
        WinitNamedKey::PageUp => NamedKey::PageUp,
        WinitNamedKey::PageDown => NamedKey::PageDown,
        WinitNamedKey::ArrowUp => NamedKey::ArrowUp,
        WinitNamedKey::ArrowDown => NamedKey::ArrowDown,
        WinitNamedKey::ArrowLeft => NamedKey::ArrowLeft,
        WinitNamedKey::ArrowRight => NamedKey::ArrowRight,
        WinitNamedKey::Shift => NamedKey::Shift,
        WinitNamedKey::Control => NamedKey::Control,
        WinitNamedKey::Alt => NamedKey::Alt,
        WinitNamedKey::Super => NamedKey::Meta,
        WinitNamedKey::CapsLock => NamedKey::CapsLock,
        WinitNamedKey::F1 => NamedKey::F1,
        WinitNamedKey::F2 => NamedKey::F2,
        WinitNamedKey::F3 => NamedKey::F3,
        WinitNamedKey::F4 => NamedKey::F4,
        WinitNamedKey::F5 => NamedKey::F5,
        WinitNamedKey::F6 => NamedKey::F6,
        WinitNamedKey::F7 => NamedKey::F7,
        WinitNamedKey::F8 => NamedKey::F8,
        WinitNamedKey::F9 => NamedKey::F9,
        WinitNamedKey::F10 => NamedKey::F10,
        WinitNamedKey::F11 => NamedKey::F11,
        WinitNamedKey::F12 => NamedKey::F12,
        _ => NamedKey::Unidentified,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A wedged event loop behind a busy desktop keeps the reader queue full:
    /// the warning has to fire once for the episode, not once per dropped
    /// event, and fire again only after a line gets through and a new stall
    /// starts.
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

    /// The ordering hole `Drain::is_active` closes, mirroring GTK's
    /// `a_live_event_during_an_active_drain_waits_behind_the_queued_events`.
    ///
    /// A drain pass hands queued events over one asynchronous answer at a
    /// time. Between popping the last queued event and the page answering for
    /// it the queue is empty while `loaded` is already true and the pass is
    /// still active; a live event arriving in that window used to be evaluated
    /// straight into the page and overtake the event in flight (and invert
    /// arrival order if that event was refused and requeued). It must join the
    /// back of the queue instead.
    #[test]
    fn a_live_event_during_an_active_drain_waits_behind_the_queued_events() {
        let mut queue = viewport_shell_bridge::EventQueue::new(4);
        queue.push("queued".to_owned());
        let drain = Drain::default();

        // The page's load completed and started a pass: the only queued event
        // has been popped and its delivery is in flight, so the queue is empty
        // while the pass is still active and the page is loaded.
        assert!(drain.claim());
        let in_flight = queue.pop().expect("the drained event");
        assert_eq!(in_flight, "queued");
        assert!(queue.is_empty());
        assert!(drain.is_active());

        // A live event lands in that window: the queue decision must send it
        // behind the in-flight event rather than directly into the page.
        let must_queue = live_must_queue(true, drain.is_active(), queue.is_empty());
        assert!(
            must_queue,
            "a live event was evaluated ahead of the event the active drain had in flight"
        );
        if must_queue {
            queue.push("live".to_owned());
        }

        // The in-flight delivery succeeds: the pass takes the live event next,
        // so the page sees both in arrival order.
        assert_eq!(queue.pop().as_deref(), Some("live"));
        assert!(!drain.finish());
        assert!(!drain.is_active());

        // With nothing queued and no pass running, a live event goes straight
        // in again; a page that is still loading always queues.
        assert!(!live_must_queue(true, drain.is_active(), queue.is_empty()));
        assert!(live_must_queue(false, false, true));
    }

    /// The page is written against WebKit's name for the bridge and this
    /// engine has none, so the shim is the only thing that makes `postMessage`
    /// exist — and it has to come after the sender it wraps.
    #[test]
    fn the_script_defines_the_sender_before_it_is_wrapped() {
        let script = bridge_script("test-token");
        let sender = script
            .find("window.__viewport_send")
            .expect("the sender is defined");
        let shim = script
            .find("window.webkit.messageHandlers.viewport = handler")
            .expect("the shim installs the name");
        assert!(sender < shim, "{script}");
    }

    /// The interception in `load_web_resource` matches on this host, so a
    /// script addressing a different one is a shell that silently says
    /// nothing.
    #[test]
    fn the_script_addresses_the_host_the_delegate_intercepts() {
        assert!(bridge_script("test-token").contains(&format!("http://{BRIDGE_HOST}/send?m=")));
    }

    /// One request per task rather than one per message. A fetch each is the
    /// 190-a-second path that painted 26 frames a second against the 122 this
    /// engine reaches without a compositor to talk to.
    #[test]
    fn the_script_batches_what_a_frame_produced() {
        let script = bridge_script("test-token");
        assert!(script.contains("Promise.resolve().then(flush)"), "{script}");
        // And the flag the delegate splits on, or a batch arrives as one
        // message with newlines in it.
        assert!(script.contains("&batch=1"), "{script}");
    }

    /// The injected script is the only place that knows the frame and the
    /// document, so it is where the top-frame and origin checks have to be.
    #[test]
    fn the_script_refuses_subframes_and_remote_origins() {
        let script = bridge_script("test-token");
        assert!(script.contains("window.top !== window"), "{script}");
        assert!(script.contains("bridgeOriginAllowed"), "{script}");
        assert!(script.contains("127.0.0.1"), "{script}");
        assert!(script.contains("ALLOW_REMOTE"), "{script}");
        // The file: branch mirrors is_local_shell_url: only an empty or
        // loopback host, never any file: URL.
        assert!(script.contains("host === ''"), "{script}");
        assert!(script.contains("is_local_shell_url"), "{script}");
    }

    /// The delegate refuses anything without the run's token, so the token
    /// must actually be in the request — and in the `Accept` header, not the
    /// URL, where a Resource Timing entry or a log line quoting the request
    /// would expose the session's secret.
    #[test]
    fn the_script_carries_the_runs_token_in_a_header_not_the_url() {
        let script = bridge_script("0123456789abcdef");
        assert!(
            script.contains("var TOKEN = \"0123456789abcdef\""),
            "{script}"
        );
        assert!(
            script.contains("headers: { Accept: 'application/x-viewport-bridge; t=' + TOKEN }"),
            "{script}"
        );
        assert!(
            !script.contains("&t=") && !script.contains("?t="),
            "the token is back in the request URL: {script}"
        );
    }

    /// The `Accept` header's token parameter survives the round trip through
    /// the script and is read back by the delegate; an ordinary `Accept` has
    /// no `t=` parameter and yields nothing.
    #[test]
    fn the_session_token_is_read_from_the_accept_header_parameter() {
        assert_eq!(
            accept_token("application/x-viewport-bridge; t=0123456789abcdef"),
            Some("0123456789abcdef")
        );
        assert_eq!(accept_token("t=abc"), Some("abc"));
        assert_eq!(accept_token("application/x-viewport-bridge"), None);
        assert_eq!(accept_token("*/*"), None);
        assert_eq!(accept_token(""), None);
        assert_eq!(
            accept_token("application/x-viewport-bridge; t=first; t=second"),
            Some("first")
        );
    }

    /// The token parameter the script writes is the one the delegate parses.
    #[test]
    fn the_script_writes_the_header_the_delegate_reads() {
        let script = bridge_script("0123456789abcdef");
        assert!(script.contains(TOKEN_HEADER), "{script}");
        let value = format!("{TOKEN_HEADER}0123456789abcdef");
        assert_eq!(accept_token(&value), Some("0123456789abcdef"));
    }

    /// Lines the compositor sent before the window existed are kept for the
    /// page, in arrival order, rather than discarded one per wake.
    #[test]
    fn startup_event_lines_are_kept_in_order() {
        let (tx, rx) = mpsc::channel();
        tx.send(Line::Event("{\"type\":\"first\"}".into())).unwrap();
        tx.send(Line::Event("{\"type\":\"second\"}".into()))
            .unwrap();

        let mut pending = VecDeque::new();
        assert!(
            !take_available_lines(&rx, &mut pending),
            "no close among them"
        );
        assert_eq!(
            pending.iter().cloned().collect::<Vec<_>>(),
            ["{\"type\":\"first\"}", "{\"type\":\"second\"}"]
        );

        // A later wake adds to what is already held, still in arrival order.
        tx.send(Line::Event("{\"type\":\"third\"}".into())).unwrap();
        assert!(!take_available_lines(&rx, &mut pending));
        assert_eq!(
            pending.into_iter().collect::<Vec<_>>(),
            [
                "{\"type\":\"first\"}",
                "{\"type\":\"second\"}",
                "{\"type\":\"third\"}"
            ]
        );
    }

    /// The session ending while the shell is still starting still stops it,
    /// and the events queued ahead of the close do not hide it.
    #[test]
    fn startup_lines_see_the_close_behind_events() {
        let (tx, rx) = mpsc::channel();
        tx.send(Line::Event("{\"type\":\"first\"}".into())).unwrap();
        tx.send(Line::Closed).unwrap();

        let mut pending = VecDeque::new();
        assert!(
            take_available_lines(&rx, &mut pending),
            "the close must be seen even with an event queued ahead of it"
        );
        assert_eq!(
            pending.into_iter().collect::<Vec<_>>(),
            ["{\"type\":\"first\"}"]
        );
    }

    /// A producer faster than the consumer must not grow the channel, but the
    /// session ending is not one of the messages that may be dropped.
    #[test]
    fn a_full_queue_drops_an_event_but_waits_for_the_close() {
        let (tx, rx) = mpsc::sync_channel::<Line>(1);
        assert!(forward_line(&tx, Line::Event("one".into())));
        assert!(!forward_line(&tx, Line::Event("two".into())));

        let closed = std::thread::spawn(move || {
            // The event already queued, then the close behind it.
            let _ = rx.recv();
            matches!(rx.recv(), Ok(Line::Closed))
        });
        assert!(forward_line(&tx, Line::Closed));
        assert!(closed.join().expect("the queue reader"));
    }

    /// A `shell.reload` must not be dropped behind a full inbound queue: the
    /// loop is busiest with the layout or reload that asked for it, and losing
    /// it leaves the previous page running.
    #[test]
    fn a_full_queue_keeps_a_reload_instead_of_dropping_it() {
        let (tx, rx) = mpsc::sync_channel::<Line>(1);
        assert!(forward_line(&tx, Line::Event("one".into())));
        assert!(!forward_line(&tx, Line::Event("two".into())));

        let drainer = std::thread::spawn(move || {
            let _ = rx.recv();
            match rx.recv() {
                Ok(Line::Event(json)) => json,
                _ => panic!("the reload was not the next line"),
            }
        });
        assert!(forward_line(
            &tx,
            Line::Event(r#"{"type":"shell.reload"}"#.into())
        ));
        let reload = drainer.join().expect("the queue reader");
        assert_eq!(reload, r#"{"type":"shell.reload"}"#);
    }
}

#[cfg(test)]
mod page_state_tests {
    use super::*;

    /// The origin and load gate `Shell::deliver` asks before evaluating an
    /// event into the page.
    ///
    /// Before the first document has loaded nothing may be evaluated: an
    /// unknown URL is the moment before the first load (whose built-in URL
    /// already passed the policy), not permission to dispatch into a page that
    /// does not exist yet. A document still loading has no listener to receive
    /// the events either.
    #[test]
    fn events_wait_for_a_loaded_allowed_page() {
        let mut page = PageState::default();
        assert!(
            !page.events_allowed(),
            "nothing has loaded yet: the page has no listener to dispatch to"
        );
        assert!(
            page.origin_allowed(),
            "the built-in url still governs the origin before any callback"
        );

        // A navigation to an allowed origin, still loading: held.
        page.note_url("file:///shell/index.html");
        assert!(!page.events_allowed(), "loading at an allowed origin waits");

        // Loaded: open.
        page.note_load_status(true);
        assert!(page.events_allowed());

        // Left the allowed origin: shut at the origin check, however loaded.
        page.note_url("https://example.com/");
        assert!(!page.origin_allowed(), "a remote origin is refused");
        assert!(!page.events_allowed(), "a remote origin is refused");
    }

    /// A same-document URL change — a `#fragment` navigation or a
    /// `history.pushState` — arrives through `notify_url_changed` like any
    /// other history change, but no `LoadStatus::Complete` ever re-fires for
    /// it. Clearing `loaded` on the URL change wedged the page: it stayed
    /// false and every event was refused for the rest of the session.
    #[test]
    fn a_same_document_url_change_keeps_a_loaded_page_open() {
        let mut page = PageState::default();
        page.note_url("file:///shell/index.html");
        page.note_load_status(true);
        assert!(page.events_allowed());

        // A hash change, then a pushState to another same-origin path: both
        // are URL changes only, and the page stays loaded.
        page.note_url("file:///shell/index.html#settings");
        assert!(page.events_allowed(), "a hash change wedged the page shut");
        page.note_url("file:///shell/index.html/settings");
        assert!(page.events_allowed(), "a pushState wedged the page shut");

        // An off-origin pushState is still refused at the origin check: only
        // the load state is left alone by a URL change.
        page.note_url("https://example.com/settings");
        assert!(!page.events_allowed(), "a remote origin is refused");
        assert!(!page.origin_allowed());
    }

    /// A real navigation closes the gate through the load status — `Started`
    /// (and `HeadParsed`) are not `Complete` — and the replacement document's
    /// own `Complete` is what opens it again.
    #[test]
    fn a_real_navigation_closes_the_gate_through_the_load_status() {
        let mut page = PageState::default();
        page.note_url("file:///shell/index.html");
        page.note_load_status(true);
        assert!(page.events_allowed());

        page.note_load_status(false);
        assert!(
            !page.events_allowed(),
            "a navigation still loading must not take events"
        );
        // The URL of the new document arrives while it is loading; that does
        // not open the gate.
        page.note_url("file:///shell/other.html");
        assert!(!page.events_allowed());
        page.note_load_status(true);
        assert!(page.events_allowed());
    }

    /// A reload closes the gate at the moment it is asked for, not when the
    /// engine gets round to reporting a status: `WebView::reload` sets
    /// Servo's internal status to `Started` without notifying the delegate.
    #[test]
    fn a_reload_closes_the_gate_until_the_next_complete() {
        let mut page = PageState::default();
        page.note_url("file:///shell/index.html");
        page.note_load_status(true);
        assert!(page.events_allowed());

        page.note_reload();
        assert!(
            !page.events_allowed(),
            "events went into a document being thrown away by a reload"
        );
        assert!(page.origin_allowed(), "the reload is still the same origin");
        page.note_load_status(true);
        assert!(page.events_allowed());
    }
}
