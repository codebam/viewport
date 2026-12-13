// SPDX-License-Identifier: MIT
//
// The shell, out of process, rendered by WebKitGTK.
//
// The in-process backend (`--features wpe`) embeds WPE WebKit: the compositor
// owns the engine, drives its main loop, and receives a DMA-BUF per frame. It
// works, and it costs a four-hour WebKit build that no binary cache has,
// because `wpewebkit` is packaged by nobody.
//
// This is the same shell against an engine that *is* packaged. WebKitGTK 6.0
// is prebuilt in nixpkgs — the same WebKit 2.54.2 the flake otherwise compiles
// as WPE — so the trade is: give up owning the engine, and get the engine for
// free.
//
// What that means concretely, and why it is a smaller change than it sounds:
//
// * **Pixels.** This is an ordinary Wayland client. It paints into a DMA-BUF
//   and attaches it to a surface, and the compositor imports that buffer the
//   way it imports every other client's. The zero-copy path is the one that
//   already existed; nothing about it is shell-specific any more.
//
// * **Input.** Also ordinary. The WPE backend has to translate every pointer
//   and key event into an engine call (`crates/viewport/src/shell.rs`,
//   `Command::PointerMotion` and friends); here the compositor sends
//   `wl_pointer` and `wl_keyboard` events to a surface, GTK turns them into
//   GDK events, and WebKit sees exactly what it would see in a browser.
//
// * **Frame pacing.** Also ordinary: `wl_surface::frame`. The invitation the
//   compositor already sends every other client is what paces the shell.
//
// * **The bridge.** WebKitGTK has the same user-content API WPE does, so
//   `window.webkit.messageHandlers.viewport` exists here for real rather than
//   being shimmed in, and `data/shell/*.js` needs no edit at all. The far side
//   is the compositor's control socket, which already speaks exactly this
//   protocol to `viewportctl` and the tests.
//
// The one thing that is genuinely different: the shell can now die without
// taking the compositor with it, and the compositor can restart it without
// restarting itself.

use std::rc::Rc;

use anyhow::{anyhow, Result};
use gtk4 as gtk;
use viewport_shell_bridge::{init_tracing, EventQueue, Line, Options, DEFAULT_QUEUE_LIMIT};
// One prelude, not two: webkit6's re-exports the GTK traits this uses, and
// importing both is an unused import rather than a missing one.
use webkit6::prelude::*;

/// The `app_id` this window carries.
///
/// Not how the compositor identifies the shell — that is done by handing this
/// process a Wayland connection it created for the purpose, which no other
/// client can claim. This is for everything else: a taskbar, a screen reader,
/// a log.
const APP_ID: &str = "dev.viewport.shell";

/// How many web-process crashes before this is a fault rather than a mishap.
const WEB_PROCESS_CRASH_LIMIT: u32 = 3;

/// The exit status that asks the compositor to start this again without
/// WebKit's DMA-BUF renderer. Read by `crate::shell_client` on the compositor
/// side; the number is arbitrary and only has to be one nothing else uses.
const RETRY_WITHOUT_DMABUF: i32 = 87;

/// How many more reloads a degraded shell gets once the crash limit is past.
///
/// Degraded is the end of the line — there is no further mode to fall back to
/// — so these are the last tries, spent slowly rather than all at once: a web
/// process that dies the moment it is given a page will die again however
/// often it is handed one, and reloading in a tight loop is a
/// WebKitWebProcess spawn storm wearing a shell as a coat.
const DEGRADED_RELOAD_LIMIT: u32 = 5;

/// The first degraded reload's wait, doubled for each one after it.
///
/// The same shape as the compositor's own restart backoff
/// (`shell_client::restart_backoff`), for the same reason: repeated fast
/// failures are a fault that trying again *right now* will not fix.
const DEGRADED_RELOAD_BACKOFF: std::time::Duration = std::time::Duration::from_secs(1);

/// And as far apart as the compositor spreads its own restarts.
const DEGRADED_RELOAD_CAP: std::time::Duration = std::time::Duration::from_secs(30);

/// The exit status of a shell that has used up every try it had.
///
/// The compositor reads this and takes the slot down rather than restarting
/// it — see `gave_up` in shell_client — which is the point of exiting rather
/// than reloading forever: handing the decision over to a supervisor that
/// knows what the code means is what turns an unbounded crash-and-reload
/// storm into a shell that stays down until a human changes something.
/// Distinct from [`RETRY_WITHOUT_DMABUF`] so the two decisions can be told
/// apart in a log or a wait status; the number is arbitrary beyond that.
const DEGRADED_EXHAUSTED: i32 = 88;

/// The bundled fallback page (`data/fallback.html`), embedded at build time.
///
/// Embedded rather than located on disk at runtime because the fallback's
/// whole job is to be there when things are broken — and a shell that failed
/// to load because its install layout is wrong would find no fallback file
/// there either. The page is a single self-contained document (inline CSS
/// and script, no external references), so embedding loses nothing. It is
/// also the same source file the in-process WPE backend loads from disk, so
/// there is still one fallback page, not two that can drift apart.
const FALLBACK_HTML: &str = include_str!("../../../data/fallback.html");

/// The URI the fallback page is loaded under, as `load_html`'s base URI.
///
/// A `file:` URI with an empty authority, chosen deliberately: the bridge
/// gates both directions on `shell_url_allowed(view.uri())`, and `about:blank`
/// (what `load_html` without a base URI reports) is not an allowed origin —
/// the fallback would render but could neither send nor receive IPC, which
/// defeats the page: it exists to list, tile and close windows while the real
/// shell is down. `file:///fallback.html` is an allowed local origin, so the
/// fallback speaks the same protocol as the shell it stands in for.
const FALLBACK_URI: &str = "file:///fallback.html";

/// What to do when the page fails to load.
#[derive(Debug, PartialEq, Eq)]
enum LoadFailureAction {
    /// Load the fallback page and report the failure handled, suppressing
    /// WebKit's own error page in favour of ours.
    ShowFallback,
    /// The fallback itself failed to load. Leave WebKit's error page alone
    /// rather than reloading the fallback in a tight loop.
    ShowWebKitError,
    /// Nothing failed: the load was superseded before it could finish, so the
    /// page that replaced it is already on its way. Report it handled and
    /// leave the view alone.
    Ignore,
}

/// Decide the response to one failed load.
///
/// The fallback is shown once per failure of the real page. A failure *of*
/// the fallback — reported under [`FALLBACK_URI`], or any failure while the
/// fallback is already on screen — must not trigger another fallback load:
/// the page that just failed is the one being retried, and retrying it
/// immediately and forever is a load loop, not a recovery. Recovery is a
/// fresh load of the real shell, driven by the compositor's `shell.reload`
/// (see `bridge`), which clears the fallback state before trying again.
///
/// `superseded` is a load that was interrupted rather than broken. WebKit
/// reports one as a failure all the same: it emits `LOAD_FAILED` with
/// `NetworkError::Cancelled` ("Load request cancelled") for the navigation a
/// new one displaces. A `shell.reload` that lands while a load is still in
/// flight does exactly that whenever it is honoured as a fresh `load_uri` —
/// the recovery path out of the fallback page — and showing the fallback then
/// would cover a shell that was about to load.
fn load_failure_action(
    failing_uri: &str,
    fallback_uri: &str,
    showing_fallback: bool,
    superseded: bool,
) -> LoadFailureAction {
    if superseded {
        LoadFailureAction::Ignore
    } else if showing_fallback || failing_uri == fallback_uri {
        LoadFailureAction::ShowWebKitError
    } else {
        LoadFailureAction::ShowFallback
    }
}

fn main() -> Result<()> {
    init_tracing();

    let args: Vec<String> = std::env::args().collect();
    let options = Options::parse_checked(&args)?;

    // GTK must not see our arguments. It parses what it recognises and
    // complains about the rest, and `--url` is not one of its.
    let app = gtk::Application::builder()
        .application_id(APP_ID)
        .flags(gtk::gio::ApplicationFlags::NON_UNIQUE)
        .build();

    let failure: Rc<std::cell::RefCell<Option<anyhow::Error>>> = Rc::new(Default::default());

    {
        let options = options.clone();
        let failure = failure.clone();
        app.connect_activate(move |app| {
            if let Err(e) = activate(app, &options) {
                *failure.borrow_mut() = Some(e);
                app.quit();
            }
        });
    }

    let code = app.run_with_args::<&str>(&[]);

    if let Some(e) = failure.borrow_mut().take() {
        return Err(e);
    }
    if code != gtk::glib::ExitCode::SUCCESS {
        return Err(anyhow!("the shell exited with {code:?}"));
    }
    Ok(())
}

fn activate(app: &gtk::Application, options: &Options) -> Result<()> {
    let manager = webkit6::UserContentManager::new();
    // This is the outbound half of the bridge, and it is the real thing rather
    // than the shim `viewport_web::BRIDGE_SHIM` installs for an engine without
    // it: registering the handler under the name `viewport` is what makes
    // `window.webkit.messageHandlers.viewport.postMessage` exist in the page.
    // `data/shell/state.js:13` looks it up by that exact path.
    manager.register_script_message_handler("viewport", None);

    // WebKit installs the native handler in every frame, and the
    // `script-message-received` signal does not say which frame sent one. This
    // runs in every frame at document start and replaces the handler with a
    // no-op in subframes, before that frame's own scripts can reach it.
    let subframe_guard = webkit6::UserScript::new(
        viewport_ipc::js::SUBFRAME_GUARD,
        webkit6::UserContentInjectedFrames::AllFrames,
        webkit6::UserScriptInjectionTime::Start,
        &[],
        &[],
    );
    manager.add_script(&subframe_guard);

    let view = webkit6::WebView::builder()
        .user_content_manager(&manager)
        .build();

    // The shell paints the whole desktop, including the wallpaper, so there is
    // nothing behind it that should ever show through. Left at the default,
    // the page's own background is composited over WebKit's white, and a shell
    // that has not finished loading flashes white across every monitor.
    //
    // Unless the compositor says there is something back there — a terminal
    // drawn as the wallpaper — in which case this colour is precisely what
    // would cover it, and the page composites over nothing instead. The white
    // flash is traded for the desktop being briefly see-through while the page
    // loads, which is the right way round: one is a bug and the other is what
    // was asked for.
    let behind = std::env::var_os("VIEWPORT_SHELL_TRANSPARENT").is_some();
    view.set_background_color(if behind {
        &gtk::gdk::RGBA::TRANSPARENT
    } else {
        &gtk::gdk::RGBA::BLACK
    });

    if options.inspector {
        if let Some(settings) = webkit6::prelude::WebViewExt::settings(&view) {
            settings.set_enable_developer_extras(true);
        }
    }

    // The shell page failing to load, and the web process rendering it dying,
    // are the two ways a shell comes up blank, each of which is silent by
    // default and indistinguishable from the other in a screenshot. The WPE
    // backend has a `CrashSink` for the second of these for exactly this
    // reason.
    //
    // On a failed load the bundled fallback page (`data/fallback.html`)
    // replaces WebKit's error page. It speaks the same IPC as the real shell —
    // it lists, tiles and closes windows — so the desktop keeps working while
    // the real page is unreachable, and the IPC loop below keeps running into
    // it. The failure is logged with its URL and error before the fallback is
    // loaded, so the reason is in the log either way.
    //
    // The fallback is shown once (see `load_failure_action`): a failure of the
    // fallback itself leaves WebKit's error page in place rather than looping.
    // Recovery is a fresh load of the real shell — the compositor's
    // `shell.reload`, which the bridge honours from the fallback too — and
    // that clears the fallback state before trying again.
    let showing_fallback = Rc::new(std::cell::Cell::new(false));
    {
        let showing_fallback = showing_fallback.clone();
        view.connect_load_failed(move |view, _, uri, error| {
            // A load interrupted by another one is reported here as a failure
            // too: `LOAD_FAILED` with `NetworkError::Cancelled`, "Load request
            // cancelled", for the navigation the new one displaced. A
            // `shell.reload` landing while a load is still in flight does that
            // whenever it is honoured as a fresh `load_uri` — the recovery out
            // of the fallback page — and nothing failed there: the load it
            // replaced is the one being retried. Logged at debug because there
            // is no fault to report, and the reload's own line says what
            // happened.
            let superseded = error.matches(webkit6::NetworkError::Cancelled);
            if superseded {
                tracing::debug!("a load of {uri} was superseded before it finished: {error}");
            } else {
                tracing::error!("the shell page failed to load from {uri}: {error}");
            }
            match load_failure_action(uri, FALLBACK_URI, showing_fallback.get(), superseded) {
                LoadFailureAction::ShowFallback => {
                    showing_fallback.set(true);
                    view.load_html(FALLBACK_HTML, Some(FALLBACK_URI));
                    // True: handled. The fallback page is on its way, and
                    // WebKit's own error page would only cover it.
                    true
                }
                LoadFailureAction::ShowWebKitError => {
                    // False: let WebKit show its own error page. The fallback
                    // already failed once; loading it again in a loop helps
                    // nothing, and a blank page says even less than its does.
                    false
                }
                // Handled, and nothing to show: the page that displaced this
                // load is already loading, and an error page would cover it.
                LoadFailureAction::Ignore => true,
            }
        });
    }
    // WebKit's web process can die without taking this one with it, and when
    // it does the window keeps showing the last frame it painted — a desktop
    // that is a photograph. So: relaunch it by reloading, which is what the
    // WPE backend's `CrashSink` does for the same event.
    //
    // And if it keeps happening, stop: a run of crashes in seconds is not a
    // process that was unlucky. Exiting with `RETRY_WITHOUT_DMABUF` asks the
    // compositor to start the shell again with WebKit's DMA-BUF renderer
    // turned off, because that is the path that has actually been seen to
    // fail — the page renders through shared memory inside WebKit after that,
    // one copy more, and the window's own buffer is still a DMA-BUF, so the
    // handoff to the compositor stays zero-copy either way.
    //
    // Degraded is not a licence to reload forever, which is how it used to be
    // read: past the crash limit a degraded shell reloaded on every
    // termination without end, so one broken GPU meant WebKitWebProcesses
    // spawned back to back for as long as the session lived. There the tries
    // are counted and spread out, and when they run out the process says so
    // loudly and exits — see `DEGRADED_RELOAD_LIMIT` and `DEGRADED_EXHAUSTED`.
    {
        let crashes = std::cell::Cell::new(0u32);
        let degraded_reloads = std::cell::Cell::new(0u32);
        let degraded = std::env::var_os("WEBKIT_DISABLE_DMABUF_RENDERER").is_some();
        view.connect_web_process_terminated(move |view, reason| {
            let count = crashes.get() + 1;
            crashes.set(count);
            tracing::error!("the web process died ({reason:?}), {count} time(s)");
            if count < WEB_PROCESS_CRASH_LIMIT {
                view.reload();
                return;
            }
            if !degraded {
                tracing::error!(
                    "it has died {count} times; asking to be started again with WebKit's \
                     DMA-BUF renderer off"
                );
                std::process::exit(RETRY_WITHOUT_DMABUF);
            }

            // The last resort, spent slowly. Each wait doubles, so five tries
            // stretch over about a minute instead of one busy loop.
            let attempt = degraded_reloads.get() + 1;
            degraded_reloads.set(attempt);
            if attempt > DEGRADED_RELOAD_LIMIT {
                tracing::error!(
                    "it has died {count} times with WebKit's DMA-BUF renderer already off, \
                     and {DEGRADED_RELOAD_LIMIT} slow reloads since have each died too; \
                     there is nothing further to try from here"
                );
                std::process::exit(DEGRADED_EXHAUSTED);
            }
            let delay = DEGRADED_RELOAD_BACKOFF
                .checked_mul(1u32 << (attempt - 1))
                .unwrap_or(DEGRADED_RELOAD_CAP)
                .min(DEGRADED_RELOAD_CAP);
            tracing::error!(
                "it has died {count} times with WebKit's DMA-BUF renderer already off; \
                 reloading in {}s (degraded reload {attempt}/{DEGRADED_RELOAD_LIMIT})",
                delay.as_secs()
            );
            // Waited out on the main loop rather than slept through: this
            // handler runs on the GTK thread, and a process that cannot render
            // still owns the window everyone can see.
            let view = view.clone();
            gtk::glib::timeout_add_seconds_local(delay.as_secs().max(1) as u32, move || {
                view.reload();
                gtk::glib::ControlFlow::Break
            });
        });
    }

    let window = gtk::ApplicationWindow::builder()
        .application(app)
        .title("viewport shell")
        // The compositor gives this window the whole output layout and draws
        // it under everything. A decoration would be a titlebar on the
        // desktop itself.
        .decorated(false)
        .child(&view)
        .build();

    // The window under the page, which is opaque by default and is *not* the
    // same thing as the web view's background colour.
    //
    // Setting the view's background to transparent only stops WebKit painting
    // one; what shows through then is GTK's own window background — Adwaita's
    // #353535 — and that covered the wallpaper terminal just as thoroughly as
    // black would have. Both have to go, and the window's is CSS.
    if behind {
        let css = gtk::CssProvider::new();
        // `load_from_data`, not `load_from_string`: the latter needs the v4_12
        // feature on the gtk4 crate, and this backend builds against whatever
        // GTK the system has.
        css.load_from_data("window, window > * { background: transparent; }");
        gtk::style_context_add_provider_for_display(
            &gtk::prelude::WidgetExt::display(&window),
            &css,
            gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
        );
    }

    bridge(&view, &manager, options, app, &showing_fallback)?;

    view.load_uri(&options.url);
    window.present();
    Ok(())
}

/// Hand one line to the UI loop, without blocking on an ordinary event.
///
/// The reader cannot block on a message — a compositor that sees one stop
/// reading drops the whole shell — so a full queue drops it. `Line::Closed` is
/// not one of a run of events: it is the session ending, and it is exactly
/// when the queue is full (a UI thread wedged in a relayout, the case the
/// bound exists for) that losing it would leave a live window on a dead
/// socket. The socket is closed by then, so waiting for a slot outlasts
/// nothing.
fn forward_line(tx: &async_channel::Sender<Line>, line: Line) -> bool {
    match line {
        Line::Closed => tx.send_blocking(Line::Closed).is_ok(),
        line => tx.try_send(line).is_ok(),
    }
}

/// Wire the page to the compositor, in both directions.
///
/// The socket, its two threads and the framing are
/// `viewport_shell_bridge`; what is here is the part that is WebKit's — the
/// script message handler outbound, and an evaluated script inbound.
fn bridge(
    view: &webkit6::WebView,
    manager: &webkit6::UserContentManager,
    options: &Options,
    app: &gtk::Application,
    showing_fallback: &Rc<std::cell::Cell<bool>>,
) -> Result<()> {
    // Bounded like the outbound queue: a UI thread that is busy with a
    // relayout or a reload must not let the reader thread grow this for the
    // life of the session. The reader cannot block — the compositor would
    // then drop the whole shell — so an overflow is dropped.
    let (in_tx, in_rx) = async_channel::bounded::<Line>(DEFAULT_QUEUE_LIMIT);
    let out = viewport_shell_bridge::connect(&options.socket, move |line| {
        // A closed channel means the loop below has already stopped, which is
        // to say the process is on its way out.
        if !forward_line(&in_tx, line) {
            tracing::warn!("the shell's incoming queue is full; dropping a message");
        }
    })?;

    // The signal says nothing about the sending frame, so the view's main
    // frame URI is re-read for every message: a navigation away from an
    // allowed origin revokes the bridge immediately, and the subframe guard
    // script above keeps subframes from installing their own.
    let policy_view = view.clone();
    let warned = Rc::new(std::cell::Cell::new(false));
    manager.connect_script_message_received(Some("viewport"), move |_, value| {
        let allowed = match policy_view.uri() {
            Some(uri) => viewport_ipc::js::shell_url_allowed(&uri),
            None => false,
        };
        if !allowed {
            if !warned.replace(true) {
                tracing::warn!(
                    "dropping a page-to-compositor message: the main frame's URI is not \
                     a file:/loopback origin, or the document has gone away; set {}=1 \
                     to allow a remote shell",
                    viewport_ipc::js::ALLOW_REMOTE_SHELL_ENV
                );
            }
            return;
        }

        // The compositor accepts either a JSON string or a live object, so
        // page authors can call postMessage({...}) without stringifying by
        // hand (`src/web.c:63`). Preserve that.
        let json = if value.is_string() {
            value.to_str().to_string()
        } else {
            match value.to_json(0) {
                Some(json) => json.to_string(),
                None => {
                    tracing::warn!("the page posted something that is not JSON");
                    return;
                }
            }
        };
        out.send(json);
    });

    // Events that arrived before the page could receive them.
    //
    // The compositor starts broadcasting the moment it accepts the connection,
    // and the connection is made before the page has finished loading —
    // deliberately, so nothing that happens during the load is missed. A
    // script evaluated against a document that does not exist yet is dropped
    // on the floor, so they wait here instead.
    //
    // Bounded, because "before the page has finished loading" has no natural
    // end: a page that never reaches Committed — a load failure, a web
    // process dying before it got there — would otherwise queue everything
    // the desktop did for as long as the shell was up. Past the limit the
    // oldest event goes, which is the one the page would make least of.
    let queue: Rc<std::cell::RefCell<EventQueue>> =
        Rc::new(std::cell::RefCell::new(EventQueue::with_default_limit()));
    let loaded = Rc::new(std::cell::Cell::new(false));

    {
        let queue = queue.clone();
        let loaded = loaded.clone();
        view.connect_load_changed(move |view, event| match event {
            webkit6::LoadEvent::Committed => {
                // Committed, not Finished: the document and its scripts exist
                // here, and waiting for every subresource would hold the
                // desktop's state back behind a slow image.
                loaded.set(true);
                let dropped = {
                    let mut queue = queue.borrow_mut();
                    let dropped = queue.take_dropped();
                    for json in queue.drain() {
                        post(view, &json);
                    }
                    dropped
                };
                // Said here rather than per drop: a busy desktop behind a page
                // that never commits sheds hundreds of events a second, and
                // each line would be the same line.
                if dropped > 0 {
                    tracing::warn!(
                        "the page committed after {dropped} queued event(s) had been dropped"
                    );
                }
            }
            webkit6::LoadEvent::Started => {
                // A reload throws the page away, so anything queued for the
                // old one is stale and anything sent to the new one has to
                // wait for it.
                loaded.set(false);
            }
            _ => {}
        });
    }

    {
        let view = view.clone();
        let app = app.clone();
        let showing_fallback = showing_fallback.clone();
        let shell_url = options.url.clone();
        gtk::glib::spawn_future_local(async move {
            while let Ok(line) = in_rx.recv().await {
                match line {
                    Line::Event(json) => {
                        // The one message meant for the shell process rather
                        // than the page. The compositor's reload binding used
                        // to be a call into the engine it owned; out of
                        // process it has to travel like everything else.
                        if viewport_shell_bridge::is_reload(&json) {
                            // From the fallback page a plain reload would
                            // reload the fallback, not the shell, so recovery
                            // loads the real URL afresh. That covers the
                            // `shell.reload` the compositor sends after the
                            // shell server comes back, and the web-process
                            // crash handler's reloads land here too. Clear the
                            // fallback state first, so a failure of the retry
                            // may show the fallback again rather than being
                            // mistaken for a failure of it.
                            if showing_fallback.get() {
                                showing_fallback.set(false);
                                tracing::info!("reloading the shell from the fallback page");
                                view.load_uri(&shell_url);
                            } else {
                                let allowed = view
                                    .uri()
                                    .is_some_and(|uri| viewport_ipc::js::shell_url_allowed(&uri));
                                if allowed {
                                    tracing::info!("reloading the shell");
                                    view.reload_bypass_cache();
                                } else {
                                    tracing::warn!(
                                        "refusing to reload a page that left the allowed shell origin"
                                    );
                                }
                            }
                            continue;
                        }
                        if loaded.get() {
                            post(&view, &json);
                        } else {
                            queue.borrow_mut().push(json);
                        }
                    }
                    Line::Closed => {
                        // The compositor closed the socket, which means the
                        // session is over. Staying up would leave a browser
                        // window showing a desktop that no longer exists.
                        tracing::info!("the compositor closed the socket; stopping");
                        app.quit();
                        return;
                    }
                }
            }
        });
    }

    Ok(())
}

/// Deliver one event to the page.
///
/// The script is built by `viewport_ipc::js`, which is also what the in-process
/// WPE backend evaluates — the shell must not be able to tell which engine is
/// underneath it from the message it receives.
fn post(view: &webkit6::WebView, json: &str) {
    // The inbound half checks the current URI on every message; the outbound
    // half needs the same check, because a page that navigated to a remote
    // origin would otherwise be handed the desktop's private events.
    let allowed = view
        .uri()
        .is_some_and(|uri| viewport_ipc::js::shell_url_allowed(&uri));
    if !allowed {
        return;
    }
    view.evaluate_javascript(
        &viewport_ipc::js::dispatch(json),
        None,
        None,
        gtk::gio::Cancellable::NONE,
        |_| {},
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_failed_shell_load_shows_the_fallback_once() {
        // The real page failed, the fallback is not on screen yet: show it.
        assert_eq!(
            load_failure_action(
                "file:///usr/share/viewport/shell/index.html",
                FALLBACK_URI,
                false,
                false
            ),
            LoadFailureAction::ShowFallback
        );
        assert_eq!(
            load_failure_action("http://127.0.0.1:8080/", FALLBACK_URI, false, false),
            LoadFailureAction::ShowFallback
        );
    }

    #[test]
    fn a_superseded_load_is_not_a_failure() {
        // A `shell.reload` that interrupts a pending load is reported by
        // WebKit as a cancelled load, not as a broken one. The page it
        // displaced is the one being retried, so the fallback must not be
        // loaded over a shell that is already coming up.
        assert_eq!(
            load_failure_action(
                "file:///usr/share/viewport/shell/index.html",
                FALLBACK_URI,
                false,
                true
            ),
            LoadFailureAction::Ignore
        );
        // Even from the fallback page, where the load interrupted is the
        // fallback the reload is trying to leave: nothing to show either way.
        assert_eq!(
            load_failure_action(FALLBACK_URI, FALLBACK_URI, true, true),
            LoadFailureAction::Ignore
        );
    }

    #[test]
    fn a_failed_fallback_load_does_not_loop() {
        // The fallback itself failed, reported under its own URI: leave
        // WebKit's error page alone rather than reloading it forever.
        assert_eq!(
            load_failure_action(FALLBACK_URI, FALLBACK_URI, false, false),
            LoadFailureAction::ShowWebKitError
        );
        // …and likewise any failure while the fallback is already showing,
        // whatever URI it is reported under.
        assert_eq!(
            load_failure_action("file:///shell/index.html", FALLBACK_URI, true, false),
            LoadFailureAction::ShowWebKitError
        );
    }

    #[test]
    fn the_fallback_origin_is_allowed_so_the_bridge_survives_it() {
        // The fallback speaks IPC to stay useful while the shell is down, so
        // its URI must pass the same origin gate the bridge enforces. This is
        // the property `about:blank` (no base URI) would have broken.
        assert!(viewport_ipc::js::shell_url_allowed(FALLBACK_URI));
        // …and the embedded page is the shipped one, not an empty string or a
        // placeholder that drifted from `data/fallback.html`.
        assert!(FALLBACK_HTML.contains("Shell unavailable"));
    }

    #[test]
    fn a_full_queue_drops_an_event_but_waits_for_the_close() {
        let (tx, rx) = async_channel::bounded::<Line>(1);
        assert!(forward_line(&tx, Line::Event("one".into())));
        assert!(!forward_line(&tx, Line::Event("two".into())));

        let closed = std::thread::spawn(move || {
            // The event already queued, then the close behind it.
            let _ = rx.recv_blocking();
            matches!(rx.recv_blocking(), Ok(Line::Closed))
        });
        assert!(forward_line(&tx, Line::Closed));
        assert!(closed.join().expect("the queue reader"));
    }
}
