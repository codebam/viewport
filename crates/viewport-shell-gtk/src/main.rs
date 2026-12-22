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
// is prebuilt in nixpkgs — the same WebKit 2.54.3 the flake otherwise compiles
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
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{anyhow, Result};
use gtk4 as gtk;
use viewport_shell_bridge::{
    env_flag, init_tracing, EventQueue, Line, Options, DEFAULT_QUEUE_LIMIT,
};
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

/// How long the shell has to have stayed up for a web-process death to be
/// read as starting a new run rather than continuing the last one.
///
/// Both limits above are budgets for one *run* of deaths, not for the life of
/// the process: a desktop up for a week that has lost its web process eight
/// times over that week is healthy, and one that loses it eight times in eight
/// seconds is not. Without this the counters only ever climbed, so the crash
/// limit was really "eighty-eight deaths, ever" — and 88 is what the
/// compositor reads as a shell that gave up (`shell_client::gave_up`): it
/// stops restarting that slot and the desktop stays blank, which is the exact
/// failure these limits exist to avoid.
///
/// The same number as the compositor's `shell_client::RESTART_WINDOW`, and
/// measured the way `restart_backoff` measures it — from the previous death,
/// not from the start of the run — because a run that began a minute ago and
/// has died every few seconds since is one fault, not a healthy week. Defined
/// on both sides of the fork like the exit codes above; `crate::shell::budget`
/// is the in-process backend's half of the same decision.
const STABLE_WINDOW: std::time::Duration = std::time::Duration::from_secs(60);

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

/// What the view is showing, for deciding what a failed load, a dead web
/// process or the compositor's `shell.reload` does next.
///
/// Three states, not a `showing_fallback` boolean: after the fallback itself
/// fails to load the fallback is no longer on screen but WebKit's own error
/// page is — a state a boolean could not name. Reloading that error page means
/// re-requesting whatever URI it reports, which is the failed synthetic
/// [`FALLBACK_URI`] (no file behind it) or an origin the bridge refuses, and
/// either one strands the desktop there until the shell is restarted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum Showing {
    /// The shell page at the configured URL — or still on its way there,
    /// before any load has been refused or failed.
    #[default]
    Shell,
    /// The bundled fallback page, loaded under [`FALLBACK_URI`].
    Fallback,
    /// WebKit's own error page, shown after the fallback itself failed to load.
    ErrorPage,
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
    showing: Showing,
    superseded: bool,
) -> LoadFailureAction {
    if superseded {
        LoadFailureAction::Ignore
    } else if showing == Showing::Fallback || failing_uri == fallback_uri {
        LoadFailureAction::ShowWebKitError
    } else {
        LoadFailureAction::ShowFallback
    }
}

/// What loading the shell back means, given what the view is showing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Reload {
    /// Re-request the document on screen: `view.reload()` after a crash,
    /// `view.reload_bypass_cache()` for a forced reload.
    InPlace,
    /// Load the embedded fallback page under [`FALLBACK_URI`].
    LoadFallback,
    /// Load the configured shell URL afresh.
    LoadShell,
}

/// What a web-process death should load to bring the shell back.
///
/// Only a shell page that is still on the allowed origin is reloaded with
/// `view.reload()`. The fallback page is the one document a crash must *not*
/// reload: its URI is the synthetic [`FALLBACK_URI`] put there as `load_html`'s
/// base URI, and there is no such file, so re-requesting it reports a load
/// error and replaces the fallback with WebKit's error page. WebKit's error
/// page — and any page that left the allowed shell origin — is not recovered by
/// reloading what is on screen either; both load the configured shell URL
/// afresh.
fn crash_reload(showing: Showing, origin_allowed: bool) -> Reload {
    match showing {
        Showing::Fallback => Reload::LoadFallback,
        Showing::Shell if origin_allowed => Reload::InPlace,
        Showing::Shell | Showing::ErrorPage => Reload::LoadShell,
    }
}

/// What the compositor's `shell.reload` should load.
///
/// A shell document that is still on the allowed origin is reloaded, bypassing
/// the cache as a shell being edited live expects. From the fallback page,
/// WebKit's error page, or a page that left the allowed origin there is
/// nothing worth reloading — the fallback's URI names no file, and the others
/// are refused or re-request the wrong document — so the reload is a fresh
/// load of the configured shell URL. That is also what clears the fallback and
/// error state, so a failure of the retry shows the fallback again instead of
/// being mistaken for a failure of it.
fn forced_reload(showing: Showing, origin_allowed: bool) -> Reload {
    match showing {
        Showing::Shell if origin_allowed => Reload::InPlace,
        Showing::Shell | Showing::Fallback | Showing::ErrorPage => Reload::LoadShell,
    }
}

/// Carry out a [`Reload`] decision against `view`.
///
/// `bypass_cache` is the compositor's forced reload — the escape hatch for a
/// shell being edited live — and applies to a plain reload of the shell page
/// only; the fallback and shell-URL loads are fresh loads either way.
fn apply_reload(
    view: &webkit6::WebView,
    showing: &Rc<std::cell::Cell<Showing>>,
    action: Reload,
    bypass_cache: bool,
    shell_url: &str,
) {
    match action {
        Reload::InPlace => {
            if bypass_cache {
                view.reload_bypass_cache();
            } else {
                view.reload();
            }
        }
        // `load_html` of the embedded document, not `view.reload()`: the
        // document's URI is the synthetic `FALLBACK_URI`, which names no file,
        // so re-requesting it would report a load error and replace the
        // fallback with WebKit's error page.
        Reload::LoadFallback => view.load_html(FALLBACK_HTML, Some(FALLBACK_URI)),
        Reload::LoadShell => {
            // Clear the fallback/error state first, so a failure of this retry
            // is classified as a failure of the shell page and shows the
            // fallback again rather than being mistaken for a failure of it.
            showing.set(Showing::Shell);
            view.load_uri(shell_url);
        }
    }
}

/// What the shell does about one dead web process.
#[derive(Debug, Clone, PartialEq, Eq)]
enum TerminationAction {
    /// Reload at once: an ordinary mishap.
    ReloadNow,
    /// Reload after this wait, because trying again *immediately* is what a
    /// repeated failure does not need.
    ReloadAfter(std::time::Duration),
    /// Stop this process with this exit status, handing the decision to the
    /// compositor that supervises it.
    Exit(i32),
    /// Do nothing at all: the termination was asked for.
    Ignore,
}

/// How many times, and in which way, this run's web process has died.
///
/// The counters are per run, not per process lifetime: [`STABLE_WINDOW`] of
/// the shell staying up between two deaths is what separates a week of
/// unrelated mishaps from a fault, so a death that arrives after such a quiet
/// spell starts the run over and both budgets come back in full.
///
/// Kept out of the signal handler because that is otherwise only reachable by
/// crashing a real WebKit, and this judgement is the whole point of the
/// handler — the same reason `load_failure_action` above is a plain function.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct TerminationCounts {
    /// Deaths that count against [`WEB_PROCESS_CRASH_LIMIT`].
    crashes: u32,
    /// Every death that was not asked for, which is the number the log quotes.
    died: u32,
    /// The spread-out reloads spent so far, by a degraded shell or by a page
    /// that keeps eating the memory limit.
    slow_reloads: u32,
    /// When the last death was; `None` before the first, and cleared when a
    /// quiet spell ends the run.
    last: Option<std::time::Instant>,
}

impl TerminationCounts {
    /// Record one death at `now`, and answer its place in the run.
    ///
    /// A death a full [`STABLE_WINDOW`] after the last one begins a new run,
    /// which is what gives both budgets back to a shell that has stayed up
    /// since.
    fn died(&mut self, now: std::time::Instant) -> u32 {
        self.forget_quiet_run(now);
        self.last = Some(now);
        self.died = self.died.saturating_add(1);
        self.died
    }

    /// Record one renderer crash, and answer its place in the run's budget.
    fn crash(&mut self) -> u32 {
        self.crashes = self.crashes.saturating_add(1);
        self.crashes
    }

    /// Record one spread-out reload, and answer its place in the run.
    fn slow_reload(&mut self) -> u32 {
        self.slow_reloads = self.slow_reloads.saturating_add(1);
        self.slow_reloads
    }

    /// Start a new run if the previous death is too old to belong to this one.
    ///
    /// Measured from the previous death rather than from the start of the run,
    /// the way the compositor's `restart_backoff` and the WPE backend's
    /// `shell::budget` measure theirs: a burst that began a minute ago and has
    /// died every few seconds since is still one fault.
    fn forget_quiet_run(&mut self, now: std::time::Instant) {
        let quiet = self
            .last
            .is_some_and(|last| now.saturating_duration_since(last) >= STABLE_WINDOW);
        if quiet {
            *self = Self::default();
        }
    }
}

fn termination_action(
    reason: webkit6::WebProcessTerminationReason,
    counts: &mut TerminationCounts,
    degraded: bool,
    now: std::time::Instant,
) -> TerminationAction {
    use webkit6::WebProcessTerminationReason::{ExceededMemoryLimit, TerminatedByApi};

    // Terminated by an API call, which for this shell means the engine asked
    // for the web process to go: WebKit terminates it exactly this way while a
    // view is being destroyed. Nothing in this process calls
    // `terminate_web_process`, so the engine's own teardown is the only way
    // this arrives. It is not a fault, so it is neither counted nor reloaded —
    // and it must not exit 87, which asks the compositor to start this shell
    // again just as the session is being torn down.
    if reason == TerminatedByApi {
        return TerminationAction::Ignore;
    }
    counts.died(now);

    // A page that ran out of memory is a failure, but not the renderer failure
    // exit 87 exists for: turning WebKit's DMA-BUF renderer off does nothing
    // for it. Reloading at once is worse than useless — the fresh web process
    // loads the same page and eats the same limit — so the death is spent on
    // the counted, spread-out ladder, which stops instead of spawning forever.
    if reason == ExceededMemoryLimit {
        return slow_reload(counts);
    }

    // Everything else is a renderer crash: `Crashed`, and any variant a later
    // WebKit adds that this build cannot name, because refusing to act on the
    // unknown would leave the desktop showing a photograph of itself (the same
    // rule `viewport_web::webkit::Termination::from_raw` follows). This is the
    // budget the exit-87 remedy is spent against.
    counts.crash();
    if counts.crashes < WEB_PROCESS_CRASH_LIMIT {
        return TerminationAction::ReloadNow;
    }
    if !degraded {
        return TerminationAction::Exit(RETRY_WITHOUT_DMABUF);
    }
    slow_reload(counts)
}

/// One of the counted, spread-out reloads, for a shell that has run past the
/// point where trying again immediately could plausibly help.
///
/// Each wait doubles, so [`DEGRADED_RELOAD_LIMIT`] tries stretch over about a
/// minute instead of one busy loop; past the limit the process gives up rather
/// than reload forever.
fn slow_reload(counts: &mut TerminationCounts) -> TerminationAction {
    let attempt = counts.slow_reload();
    if attempt > DEGRADED_RELOAD_LIMIT {
        return TerminationAction::Exit(DEGRADED_EXHAUSTED);
    }
    TerminationAction::ReloadAfter(degraded_backoff(attempt))
}

/// The wait before degraded reload number `attempt`, counting from one.
///
/// `DEGRADED_RELOAD_BACKOFF` doubled `attempt - 1` times and clamped to
/// `DEGRADED_RELOAD_CAP`. The cap is what a raised [`DEGRADED_RELOAD_LIMIT`]
/// would run into, and `checked_*` is what keeps even a nonsensical attempt
/// from panicking on the shift or wrapping a `Duration`.
fn degraded_backoff(attempt: u32) -> std::time::Duration {
    let doublings = attempt.saturating_sub(1);
    let factor = 1u32.checked_shl(doublings).unwrap_or(u32::MAX);
    DEGRADED_RELOAD_BACKOFF
        .checked_mul(factor)
        .unwrap_or(DEGRADED_RELOAD_CAP)
        .min(DEGRADED_RELOAD_CAP)
}

/// The one back-off reload waiting out its delay, if any.
///
/// A death's answer is sometimes to reload after a wait, and the wait is a
/// timer on the main loop whose id used to be discarded on the spot. That
/// made every pending reload unstoppable: a `shell.reload` landing during
/// the wait started the load the timer was counting down to, and the stale
/// timer fired over a page that was coming up fine — a second web process
/// spawned over it, and crash budget burned on a death that never happened.
/// A second death during the wait armed a second timer beside the first, so
/// the stale one fired *early*, before its own back-off had run.
///
/// Keeping the id is what makes a pending reload cancellable, and
/// [`PendingReload::cancel`] is what every path that starts a load itself
/// now calls first: the reload timer is never the second thing to reload.
/// Arming a new back-off cancels the old one, which is what stops two of
/// them from running alongside each other at all.
///
/// `SourceId` is not `Clone` — it consumes itself to remove — so the box
/// swaps the id out rather than copying it, and `None` is what a fired or
/// cancelled timer leaves behind. Both slots live on the GTK thread, which
/// is the only thread that can touch either a local timer or this box.
struct PendingReload {
    // A `RefCell`, not a `Cell`: `SourceId` is deliberately not `Copy` (so it
    // can only be removed once), and a `Cell` can only hand out `Copy`
    // values. The borrow is what makes the id inspectable without copying it.
    source: Rc<std::cell::RefCell<Option<gtk::glib::SourceId>>>,
}

impl PendingReload {
    fn new() -> Self {
        Self {
            source: Rc::new(std::cell::RefCell::new(None)),
        }
    }

    /// Whether a back-off reload is currently waiting out its delay.
    ///
    /// Exercised only by the tests below; the handler never branches on it,
    /// because cancelling an absent timer is already a no-op — that is what
    /// lets every reload site cancel unconditionally. (`#[cfg(test)]` on the
    /// method rather than `#[allow(dead_code)`, so the check is not a
    /// suppression that outlives its reason.)
    #[cfg(test)]
    fn is_pending(&self) -> bool {
        self.source.borrow().is_some()
    }

    /// Stop the pending reload, if there is one, so that it never fires.
    ///
    /// Removing a source that already fired or was already removed is a
    /// programmer error in glib (`SourceId::remove` panics on it), so the
    /// taken-out `Option` is what guards it: only a live timer's id can ever
    /// be here, because firing clears the slot before doing its work.
    fn cancel(&self) {
        if let Some(source) = self.source.borrow_mut().take() {
            source.remove();
        }
    }

    /// Wait `delay` out on the main loop, then run `reload`.
    ///
    /// Any reload already waiting is cancelled first — a second death
    /// replaces the first death's wait rather than running beside it — and
    /// the wait itself is the same whole seconds the crash handler has
    /// always used, one second at the least because a sub-second back-off
    /// is not a back-off.
    fn arm<F>(&self, delay: std::time::Duration, reload: F)
    where
        F: FnOnce() + 'static,
    {
        self.cancel();
        // The id lives in this box, which the timer's closure shares: the
        // closure needs the id back before it can be handed to the timeout,
        // and firing must clear the box before the reload runs — so a fired
        // timer's id is never removed a second time, and a reload that arms
        // a fresh timer is not cancelled by the old one's slot being cleared
        // behind it.
        let fire_source = self.source.clone();
        let id =
            gtk::glib::timeout_add_seconds_local_once(delay.as_secs().max(1) as u32, move || {
                fire_source.borrow_mut().take();
                reload();
            });
        *self.source.borrow_mut() = Some(id);
    }
}

/// Read one of the boolean switches this process is configured by.
///
/// Unset is off, and `0` is off; any other value is on. That is not a
/// general-purpose truthiness rule but WebKit's own, followed exactly on
/// purpose: `WEBKIT_DISABLE_DMABUF_RENDERER` is decided by
/// `g_strcmp0(value, "0")` in
/// `Source/WebKit/UIProcess/gtk/AcceleratedBackingStore.cpp`, so `=0` leaves
/// the DMA-BUF renderer *enabled* while `=false` (or an empty value) leaves
/// it off.
///
/// Read by presence, as this used to be, `=0` made a shell started with the
/// renderer explicitly enabled believe it had already been restarted without
/// it, so it skipped the exit-87 retry — the remedy itself — and spent
/// `DEGRADED_RELOAD_LIMIT` slow reloads before giving up with
/// `DEGRADED_EXHAUSTED`. Agreeing with WebKit in both directions is what
/// keeps the decision honest: claiming "not degraded" where WebKit has the
/// renderer off would exit 87 forever, and claiming "degraded" where WebKit
/// has it on is the dead end this fixes.
///
/// `VIEWPORT_SHELL_TRANSPARENT` is read the same way, which is also how the
/// compositor reads its own `0`-means-off switches (`state.rs`). The compositor
/// sets both to `1`. The rule itself lives once in
/// `viewport_shell_bridge::env_flag`, beside the other switches the out-of-process
/// backends share.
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
    // The supervisor exit status (87/88) the web-process handler asked to
    // leave with. GLib's `quit` carries no status of its own — `g_application_run`
    // returns 0 however the loop was left — so the handler stashes the code
    // here, quits through the application so GTK and WebKit tear down in
    // order, and `main` applies it once the loop has unwound. Exiting from
    // inside the signal handler instead would skip that teardown entirely.
    let exit_code: Rc<std::cell::Cell<Option<i32>>> = Rc::new(std::cell::Cell::new(None));

    {
        let options = options.clone();
        let failure = failure.clone();
        let exit_code = exit_code.clone();
        app.connect_activate(move |app| {
            if let Err(e) = activate(app, &options, &exit_code) {
                *failure.borrow_mut() = Some(e);
                app.quit();
            }
        });
    }

    let code = app.run_with_args::<&str>(&[]);

    if let Some(e) = failure.borrow_mut().take() {
        return Err(e);
    }
    // The loop has unwound and GTK/WebKit have shut down in order, so the
    // process exit the handler asked for can happen now, from here, with the
    // code it carried out. `fn main() -> Result<()>` maps an `Err` to 1, and
    // 1 is not 87 or 88: the compositor reads 87 as "restart without the
    // DMA-BUF renderer" and 88 as "this slot has given up", so returning the
    // error instead would lose the whole decision.
    if let Some(code) = exit_code.get() {
        std::process::exit(code);
    }
    if code != gtk::glib::ExitCode::SUCCESS {
        return Err(anyhow!("the shell exited with {code:?}"));
    }
    Ok(())
}

fn activate(
    app: &gtk::Application,
    options: &Options,
    exit_code: &Rc<std::cell::Cell<Option<i32>>>,
) -> Result<()> {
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
    let behind = env_flag("VIEWPORT_SHELL_TRANSPARENT");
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
    let showing = Rc::new(std::cell::Cell::new(Showing::Shell));
    {
        let showing = showing.clone();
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
            match load_failure_action(uri, FALLBACK_URI, showing.get(), superseded) {
                LoadFailureAction::ShowFallback => {
                    showing.set(Showing::Fallback);
                    view.load_html(FALLBACK_HTML, Some(FALLBACK_URI));
                    // True: handled. The fallback page is on its way, and
                    // WebKit's own error page would only cover it.
                    true
                }
                LoadFailureAction::ShowWebKitError => {
                    // False: let WebKit show its own error page. The fallback
                    // already failed once; loading it again in a loop helps
                    // nothing, and a blank page says even less than its does.
                    // The state records the error page: the fallback is no
                    // longer showing, so the next failure of the real shell
                    // shows the fallback again rather than being misread as a
                    // fallback failure — and a reload from the error page has
                    // to load the shell URL afresh rather than re-request
                    // whatever URI WebKit reports for it.
                    showing.set(Showing::ErrorPage);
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
    //
    // Both counts are per run, and a run ends after `STABLE_WINDOW` of the
    // shell staying up — see `TerminationCounts`. A finished load is not the
    // evidence that earns a fresh run: the reload that follows a crash commits
    // in well under a second too, so resetting on it would let a page that
    // dies immediately after every commit reload for as long as the session
    // lasted, which is the storm above. Time spent up is the only measure that
    // tells that apart from a week of unrelated deaths.
    //
    // Which of those answers a given death gets is `termination_action`'s to
    // decide, from WebKit's own `WebProcessTerminationReason` — the signal's
    // second argument, which used to be logged and then ignored, so every
    // termination in a row was counted as a crash. Two of the reasons are not
    // that: `TerminatedByApi` is the engine tearing the web process down (and
    // exiting 87 for it asks the compositor to restart a shell that is already
    // going away), and `ExceededMemoryLimit` is a failure that respawning at
    // once cannot fix, so both are spent on the counted, doubling ladder that
    // `degraded_backoff` gives its waits.
    // The one back-off timer, shared with the bridge below: every way of
    // starting a load — a crash's immediate reload, the compositor's forced
    // one — cancels it first, so a pending wait never reloads over a page
    // that was already coming up.
    //
    // The origin answer is shared with the bridge below for the same reason it
    // exists there: a crash on a page that left the allowed shell origin is
    // recovered by loading the configured shell URL, not by reloading the
    // remote page the bridge already refuses to speak to.
    let gate = OriginGate {
        allowed: Rc::new(std::cell::Cell::new(None)),
    };
    let pending_reload = Rc::new(PendingReload::new());
    {
        let counts = std::cell::Cell::new(TerminationCounts::default());
        let degraded = env_flag("WEBKIT_DISABLE_DMABUF_RENDERER");
        let exit_code = exit_code.clone();
        let app = app.clone();
        let pending_reload = pending_reload.clone();
        let showing = showing.clone();
        let gate = gate.clone();
        let shell_url = options.url.clone();
        view.connect_web_process_terminated(move |view, reason| {
            let mut state = counts.get();
            let action =
                termination_action(reason, &mut state, degraded, std::time::Instant::now());
            counts.set(state);

            match action {
                // Asked for rather than suffered. Nothing is recovered, nothing
                // is counted, and nothing exits: this is the engine on its way
                // out, not a desktop that needs rescuing.
                TerminationAction::Ignore => {
                    tracing::info!(
                        "the web process was terminated by an API call ({reason:?}); that is \
                         the engine shutting down, not a crash"
                    );
                }
                TerminationAction::ReloadNow => {
                    tracing::error!(
                        "the web process died ({reason:?}), {} time(s); reloading",
                        state.died
                    );
                    // A death supersedes any back-off still waiting out its
                    // delay — a stale timer firing over the load this one
                    // starts would spawn a second web process over it and
                    // burn crash budget on a death that never happened.
                    pending_reload.cancel();
                    // What to reload depends on what is on screen — see
                    // `crash_reload`: the fallback's URI has no file behind it
                    // and the error page or an off-origin page reloads the
                    // wrong document.
                    let action = crash_reload(showing.get(), gate.allows());
                    apply_reload(view, &showing, action, false, &shell_url);
                }
                TerminationAction::ReloadAfter(delay) => {
                    tracing::error!(
                        "the web process died ({reason:?}), {} time(s); reloading in {}s \
                         (reload {}/{DEGRADED_RELOAD_LIMIT})",
                        state.died,
                        delay.as_secs(),
                        state.slow_reloads
                    );
                    // Waited out on the main loop rather than slept through:
                    // this handler runs on the GTK thread, and a process that
                    // cannot render still owns the window everyone can see.
                    // `arm` cancels any wait already pending, so the next
                    // death replaces this one instead of running beside it.
                    // What the reload loads is decided when it fires, against
                    // what is on screen by then.
                    let view = view.clone();
                    let showing = showing.clone();
                    let gate = gate.clone();
                    let shell_url = shell_url.clone();
                    pending_reload.arm(delay, move || {
                        let action = crash_reload(showing.get(), gate.allows());
                        apply_reload(&view, &showing, action, false, &shell_url);
                    });
                }
                TerminationAction::Exit(code) => {
                    if code == RETRY_WITHOUT_DMABUF {
                        tracing::error!(
                            "it has died {} time(s); asking to be started again with WebKit's \
                             DMA-BUF renderer off",
                            state.died
                        );
                    } else {
                        tracing::error!(
                            "it has died {} time(s), and {DEGRADED_RELOAD_LIMIT} spread-out \
                             reloads since have each died too; there is nothing further to try \
                             from here",
                            state.died
                        );
                    }
                    // Quit through the application, carrying the code in
                    // `exit_code` for `main` to apply once the loop has
                    // unwound, rather than exiting here: from inside a
                    // signal handler `process::exit` would skip GTK and
                    // WebKitGTK's teardown, leaving the web process, the
                    // window and the Wayland surface to be cleaned up by
                    // the kernel closing the sockets instead.
                    exit_code.set(Some(code));
                    app.quit();
                }
            }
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

    bridge(
        &view,
        &manager,
        options,
        app,
        &showing,
        &pending_reload,
        &gate,
    )?;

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
///
/// `shell.reload` is the one event with the same status: the compositor is
/// waiting for the page to come back, and a full queue is most likely exactly
/// when the UI thread is busy with the relayout or reload that provoked it.
/// Dropping it leaves a stale page until the next reload, so this single line
/// waits for a slot too; every ordinary event stays non-blocking.
fn forward_line(tx: &async_channel::Sender<Line>, line: Line) -> bool {
    match line {
        Line::Closed => tx.send_blocking(Line::Closed).is_ok(),
        Line::Event(json) if viewport_shell_bridge::is_reload(&json) => {
            tx.send_blocking(Line::Event(json)).is_ok()
        }
        line => tx.try_send(line).is_ok(),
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
    showing: &Rc<std::cell::Cell<Showing>>,
    pending_reload: &Rc<PendingReload>,
    gate: &OriginGate,
) -> Result<()> {
    // Bounded like the outbound queue: a UI thread that is busy with a
    // relayout or a reload must not let the reader thread grow this for the
    // life of the session. The reader cannot block — the compositor would
    // then drop the whole shell — so an overflow is dropped.
    let (in_tx, in_rx) = async_channel::bounded::<Line>(DEFAULT_QUEUE_LIMIT);
    let out = viewport_shell_bridge::connect(&options.socket, move |line| {
        // A closed channel means the loop below has already stopped, which is
        // to say the process is on its way out.
        if forward_line(&in_tx, line) {
            note_queue_drained(&QUEUE_FULL_WARNED);
        } else if warn_queue_full(&QUEUE_FULL_WARNED) {
            tracing::warn!("the shell's incoming queue is full; dropping a message");
        }
    })?;

    // The origin answer for the document currently showing, recomputed only
    // when the main frame's URI changes. The signal says nothing about the
    // sending frame, so the view's main frame URI is the thing being checked
    // — but between navigations it cannot change, and re-reading `view.uri()`
    // and re-parsing it on every layout message is a GObject string copy plus
    // a classifier run to learn what the last navigation already decided.
    // Because the answer is invalidated by the URI's own `notify` emission
    // rather than by a load event, a navigation away from an allowed origin
    // revokes the bridge at the same moment it did when the URI was re-read
    // per message, and the subframe guard script above keeps subframes from
    // installing their own handler in the first place.
    //
    // `None` (no URI known) is refused, exactly as a `None` URI was per
    // message before: no document has named an allowed origin yet. The cell
    // was created by `activate` because the crash handler consults it too.
    {
        let gate = gate.clone();
        view.connect_notify_local(Some("uri"), move |view, _| {
            gate.allowed.set(
                view.uri()
                    .map(|uri| viewport_ipc::js::shell_url_allowed(&uri)),
            );
        });
    }
    let warned = Rc::new(std::cell::Cell::new(false));
    let inbound = gate.clone();
    manager.connect_script_message_received(Some("viewport"), move |_, value| {
        if !inbound.allows() {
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
    // The one drain pass, claimed across every commit and the callbacks that
    // continue it — see `Drain`.
    let drain: Rc<Drain> = Rc::new(Drain::default());

    {
        let queue = queue.clone();
        let loaded = loaded.clone();
        let drain = drain.clone();
        let gate = gate.clone();
        view.connect_load_changed(move |view, event| match event {
            webkit6::LoadEvent::Committed => {
                // Committed, not Finished: the document and its scripts exist
                // here, and waiting for every subresource would hold the
                // desktop's state back behind a slow image.
                loaded.set(true);
                let dropped = queue.borrow_mut().take_dropped();
                drain_queue(
                    WebViewPage {
                        view: view.clone(),
                        gate: gate.clone(),
                    },
                    &queue,
                    &drain,
                    &loaded,
                );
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
        let showing = showing.clone();
        let reload_gate = gate.clone();
        let pending_reload = pending_reload.clone();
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
                            // Whatever this reload starts makes any back-off
                            // still waiting out its delay redundant: the
                            // stale timer used to fire over the page this one
                            // is bringing up, spawning a second web process
                            // and spending crash budget on it.
                            pending_reload.cancel();
                            // What a reload loads depends on what is on
                            // screen — see `forced_reload`. A plain reload of
                            // the fallback page re-requests the synthetic
                            // `FALLBACK_URI`, which has no file behind it;
                            // WebKit's error page re-requests whatever failed;
                            // and a page that left the allowed origin is
                            // refused outright. Each of those stranded the
                            // shell on the wrong page until it was restarted.
                            // Recovery is a fresh load of the configured shell
                            // URL, with the fallback/error state cleared first
                            // so a failure of the retry may show the fallback
                            // again rather than being mistaken for a failure
                            // of it.
                            let action = forced_reload(showing.get(), reload_gate.allows());
                            match (action, showing.get()) {
                                (Reload::InPlace, _) => tracing::info!("reloading the shell"),
                                (_, Showing::Fallback) => {
                                    tracing::info!("reloading the shell from the fallback page")
                                }
                                (_, Showing::ErrorPage) => {
                                    tracing::info!("reloading the shell from WebKit's error page")
                                }
                                (_, Showing::Shell) => tracing::info!(
                                    "reloading the shell from outside the allowed origin"
                                ),
                            }
                            apply_reload(&view, &showing, action, true, &shell_url);
                            continue;
                        }
                        deliver_live(
                            &WebViewPage {
                                view: view.clone(),
                                gate: reload_gate.clone(),
                            },
                            &queue,
                            loaded.get(),
                            &drain,
                            json,
                        );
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

/// What the page answered about one delivery: `Ok` when the document took the
/// event, `Err` with the browser's reason when it did not, which is the one
/// thing a drain needs in order to put the event back.
type Answer = Result<(), String>;

/// The completion half of a delivery. WebKit calls it after the call that
/// started the evaluation has returned.
type Answerer = Box<dyn FnOnce(Answer)>;

/// A page that queued events are handed to.
///
/// `deliver` says whether the event was even attempted — the outbound origin
/// gate refuses a document that navigated away — and reports what the document
/// did with it through `done`, because WebKit's evaluation answers
/// asynchronously and a return value could not.
trait Page {
    fn deliver(&self, json: &str, done: Answerer) -> bool;
}

/// The cached origin-policy answer for one bridge.
///
/// `allowed` is the answer for the document currently showing, refreshed by
/// the view's `uri` notify handler (see `bridge`) whenever the main frame's
/// URI changes, and `None` before any URI is known — which is refused,
/// exactly as a `None` URI was when the answer was recomputed per message.
/// Reading the cell per message instead of re-reading and re-parsing the URI
/// is the whole cache: between navigations the URI cannot change, so the
/// answer cannot either.
#[derive(Clone)]
struct OriginGate {
    allowed: Rc<std::cell::Cell<Option<bool>>>,
}

impl OriginGate {
    /// Whether the document currently showing passed the origin policy.
    fn allows(&self) -> bool {
        self.allowed.get().unwrap_or(false)
    }
}

impl Page for WebViewPage {
    fn deliver(&self, json: &str, done: Answerer) -> bool {
        post(&self.view, &self.gate, json, done)
    }
}

/// The real page, with the origin gate its deliveries are checked against.
#[derive(Clone)]
struct WebViewPage {
    view: webkit6::WebView,
    gate: OriginGate,
}

/// Hand one live compositor event to the page, or queue it if the page cannot
/// be handed anything yet — the same two outcomes as the pre-load queue, on
/// whichever path the event arrived.
///
/// A loaded document is handed the event directly only when nothing older is
/// still owed to it: no drain pass in flight, and an empty queue. A pass is a
/// chain of asynchronous deliveries ([`drain_queue`]): `loaded` is already
/// true for the document that committed while events queued before it are
/// still being handed over one answer at a time, and a live event evaluated in
/// that window overtakes every one of them. Worse, when a queued delivery is
/// refused and requeued behind a live event that was already delivered, arrival
/// order comes out inverted rather than merely delayed. So a live event that
/// cannot go straight in joins the back of the queue: the pass in flight picks
/// it up at its next step, in order behind the events already waiting.
///
/// A non-empty queue with no pass in flight is what a refusal leaves: the
/// document that refused is gone (or is off the allowed origin), and the next
/// commit restarts the drain. A live event must queue behind the events that
/// arrived before it rather than jump them.
///
/// A document that is loaded but off the allowed shell origin is the other
/// case, and it is not the document having seen and refused the event: `post`
/// returns `false` without attempting it at all, and `done` is never called.
/// Ignoring that return — as this path used to — dropped the event on the
/// floor instead of queueing it behind the events still waiting for a page
/// back inside the shell's origin, which is what [`drain_queue`]'s requeue
/// does for the same refusal on the queued path. An attempted delivery that
/// the document refused is not this case: it was handed the event, and stays
/// logged and dropped, exactly as before.
fn deliver_live<P>(
    page: &P,
    queue: &Rc<std::cell::RefCell<EventQueue>>,
    loaded: bool,
    drain: &Rc<Drain>,
    json: String,
) where
    P: Page,
{
    let must_queue = !loaded || drain.is_active() || !queue.borrow().is_empty();
    if must_queue {
        queue.borrow_mut().push(json);
        return;
    }
    let attempted = page.deliver(
        &json,
        Box::new(|result| {
            if let Err(error) = result {
                tracing::warn!("the page refused an event: {error}");
            }
        }),
    );
    if !attempted {
        queue.borrow_mut().push(json);
    }
}

/// Deliver one event to the page.
///
/// The script is built by `viewport_ipc::js`, which is also what the in-process
/// WPE backend evaluates — the shell must not be able to tell which engine is
/// underneath it from the message it receives.
///
/// A delivery can fail, and a drain has to be able to put a failed one back in
/// the queue — so `done` carries the answer instead of it being discarded.
/// WebKit evaluates asynchronously, which is why the answer cannot be the
/// return value: it arrives long after this call, and a caller looping over a
/// queue cannot know from a return value which events the document received.
/// `Err` is the document going away underneath the delivery — a reload, an
/// error page, a web-process crash.
///
/// Returns `false` when nothing was attempted because the document is not one
/// events are handed to: it navigated away from a shell origin. `done` is never
/// called in that case.
fn post<F>(view: &webkit6::WebView, gate: &OriginGate, json: &str, done: F) -> bool
where
    F: FnOnce(Answer) + 'static,
{
    // The inbound half reads the same cached answer on every message; the
    // outbound half needs it too, because a page that navigated to a remote
    // origin would otherwise be handed the desktop's private events. The
    // answer is the one the view's `uri` notify handler computed for the
    // document showing — not a fresh read of the URI — so a delivery at
    // layout rate costs a cell read rather than a GObject string copy and a
    // classifier run.
    if !gate.allows() {
        // Once, not per event: a page on the wrong origin refuses every event,
        // and the same line at event rate is not more informative.
        static WARNED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
        if !WARNED.swap(true, std::sync::atomic::Ordering::Relaxed) {
            tracing::warn!(
                "not handing compositor events to a page that left the allowed shell origin; \
                 set {}=1 to allow a remote shell",
                viewport_ipc::js::ALLOW_REMOTE_SHELL_ENV
            );
        }
        return false;
    }
    view.evaluate_javascript(
        &viewport_ipc::js::dispatch(json),
        None,
        None,
        gtk::gio::Cancellable::NONE,
        move |result| done(result.map(|_| ()).map_err(|error| error.to_string())),
    );
    true
}

/// Whether a drain pass is already handing queued events to the page, and
/// whether a commit arrived while it was.
///
/// A pass is a chain of asynchronous deliveries — each step waits for the
/// document to answer before handing over the next event — so between steps
/// it exists only as a pending callback, and nothing about the queue says
/// one is running. That is what lets a commit start a second, parallel pass
/// unless the pass is claimed here instead: see `drain_queue`.
///
/// `again` remembers a commit that the claim turned away. Every ending of a
/// pass goes through [`Drain::finish`], which hands it back: the pass
/// restarts against the document that committed rather than leaving the
/// backlog queued behind it while live events are handed over directly.
/// Consumed by `finish`, so one remembered commit restarts one pass.
#[derive(Default)]
struct Drain {
    /// A pass is between its first delivery and its ending.
    active: std::cell::Cell<bool>,
    /// A commit landed while `active` was set.
    again: std::cell::Cell<bool>,
}

impl Drain {
    /// Whether a pass is handing the queue over right now.
    ///
    /// True from the claim until the pass ends — including while a delivery
    /// waits for the document's answer, which is exactly when `deliver_live`
    /// must queue behind it rather than hand a newer event over directly.
    fn is_active(&self) -> bool {
        self.active.get()
    }

    /// Claim the pass for a new drain, answering whether it was claimed.
    ///
    /// A refusal records the commit in `again` for the running pass to
    /// honour when it ends.
    fn claim(&self) -> bool {
        if self.active.replace(true) {
            self.again.set(true);
            false
        } else {
            true
        }
    }

    /// End the pass, answering whether a turned-away commit is waiting for
    /// a new one to start.
    fn finish(&self) -> bool {
        self.active.set(false);
        self.again.replace(false)
    }
}

/// Hand the page the events that arrived before it could take them.
///
/// One at a time, oldest first, and the next only once the page has reported
/// taking the one before. That is not politeness: `evaluate_javascript`
/// answers asynchronously, so draining the queue up front would hand over
/// events that the document — going away under a reload, crashed, or on an
/// error page — never received, with no way to tell which.
///
/// A refusal puts its event back at the front and stops the drain: it arrived
/// first and the document still has not seen it, and the events behind it stay
/// behind it, in order, for the document that comes back and commits. Leaving
/// them in the queue is the whole point — breaking out of [`EventQueue::drain`]
/// sheds everything it had not yielded, which is how the tail used to be lost.
///
/// Re-entering from the completion callback costs one stack frame per event
/// only for a page that answers before returning, which WebKit never does.
///
/// A commit that arrives while a delivery is still in flight must not start
/// a second pass. Two passes interleave freely, each popping the next event
/// — so the document is handed the queue out of order — and each refusal
/// requeues at the front, behind events the other pass already delivered:
/// an older event lands behind a newer one, which is arrival order inverted
/// rather than merely delayed. The [`Drain`] claim makes the one pass
/// single-flight instead, and remembers the commit for the pass's own ending
/// to honour — so the backlog is picked up against the document that
/// committed, and only once the pass that was running has finished with the
/// one it was handing to the document it displaced.
fn drain_queue<P>(
    page: P,
    queue: &Rc<std::cell::RefCell<EventQueue>>,
    drain: &Rc<Drain>,
    loaded: &Rc<std::cell::Cell<bool>>,
) where
    P: Page + Clone + 'static,
{
    if !drain.claim() {
        // A pass is already in flight. The commit is remembered in `again`;
        // the ending of that pass restarts against this document.
        return;
    }
    drain_step(page, queue, drain, loaded);
}

/// One step of the claimed pass: hand over the oldest queued event, or end
/// the pass if there is none left.
///
/// Every ending — an empty queue, a refusal, a gate refusal — goes through
/// [`Drain::finish`], which answers whether a commit was turned away while
/// this pass ran. If one was, the pass restarts at once against the page
/// that committed: `page` here is still the view, so the new document is
/// the one receiving, and the events it is owed are taken oldest first
/// rather than left queued behind live events handed over directly.
fn drain_step<P>(
    page: P,
    queue: &Rc<std::cell::RefCell<EventQueue>>,
    drain: &Rc<Drain>,
    loaded: &Rc<std::cell::Cell<bool>>,
) where
    P: Page + Clone + 'static,
{
    // A reload closes the gate (`LoadEvent::Started`) while the events that
    // were already in flight are still being answered. The origin gate stays
    // open for an in-place reload, so without this check the next queued
    // event would be evaluated into the outgoing document and lost with it.
    let next = if loaded.get() {
        queue.borrow_mut().pop()
    } else {
        None
    };
    let Some(json) = next else {
        if drain.finish() {
            drain_queue(page, queue, drain, loaded);
        }
        return;
    };
    let undelivered = json.clone();
    let next_page = page.clone();
    let next_queue = queue.clone();
    let next_drain = drain.clone();
    let next_loaded = loaded.clone();
    let attempted = page.deliver(
        &json,
        Box::new(move |result| match result {
            Ok(()) => drain_step(next_page, &next_queue, &next_drain, &next_loaded),
            Err(error) => {
                tracing::warn!("the page refused a queued event: {error}");
                next_queue.borrow_mut().requeue(undelivered);
                if next_drain.finish() {
                    // A commit arrived during this pass and the document that
                    // refused the event is gone. Restarting now hands the
                    // requeued event — it arrived first — to the document
                    // that committed, ahead of everything queued behind it.
                    drain_queue(next_page, &next_queue, &next_drain, &next_loaded);
                }
            }
        }),
    );
    if !attempted {
        // The document is not one events are handed to, and that is a property
        // of the page, not of this event: the rest of the queue is refused for
        // the same reason, so it stays in arrival order for a page that comes
        // back inside the shell's origin.
        queue.borrow_mut().requeue(json);
        if drain.finish() {
            drain_queue(page, queue, drain, loaded);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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

    #[test]
    fn the_environment_switches_are_read_as_booleans_not_by_presence() {
        // Unset is off, and `0` is off — the case presence-reading got wrong.
        // The rule is `viewport_shell_bridge::env_flag`'s, shared with the
        // other out-of-process backends; this pins what this process relies on
        // from it.
        use std::ffi::OsStr;
        assert!(!viewport_shell_bridge::flag_value(None));
        assert!(!viewport_shell_bridge::flag_value(Some(OsStr::new("0"))));
        // `1` is what the compositor sets on both (`shell_client.rs`).
        assert!(viewport_shell_bridge::flag_value(Some(OsStr::new("1"))));
        // Everything else stays on, `false` and an empty value included,
        // because that is WebKit's own rule: it compares against `"0"` alone
        // and disables the DMA-BUF renderer for any other value. Reading
        // `=false` as off here would exit 87 against a renderer WebKit has
        // already turned off, and be restarted into the same state forever.
        assert!(viewport_shell_bridge::flag_value(Some(OsStr::new("false"))));
        assert!(viewport_shell_bridge::flag_value(Some(OsStr::new(""))));
    }

    #[test]
    fn a_failed_shell_load_shows_the_fallback_once() {
        // The real page failed, the fallback is not on screen yet: show it.
        assert_eq!(
            load_failure_action(
                "file:///usr/share/viewport/shell/index.html",
                FALLBACK_URI,
                Showing::Shell,
                false
            ),
            LoadFailureAction::ShowFallback
        );
        assert_eq!(
            load_failure_action(
                "http://127.0.0.1:8080/",
                FALLBACK_URI,
                Showing::Shell,
                false
            ),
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
                Showing::Shell,
                true
            ),
            LoadFailureAction::Ignore
        );
        // Even from the fallback page, where the load interrupted is the
        // fallback the reload is trying to leave: nothing to show either way.
        assert_eq!(
            load_failure_action(FALLBACK_URI, FALLBACK_URI, Showing::Fallback, true),
            LoadFailureAction::Ignore
        );
    }

    #[test]
    fn a_failed_fallback_load_does_not_loop() {
        // The fallback itself failed, reported under its own URI: leave
        // WebKit's error page alone rather than reloading it forever.
        assert_eq!(
            load_failure_action(FALLBACK_URI, FALLBACK_URI, Showing::Shell, false),
            LoadFailureAction::ShowWebKitError
        );
        // …and likewise any failure while the fallback is already showing,
        // whatever URI it is reported under.
        assert_eq!(
            load_failure_action(
                "file:///shell/index.html",
                FALLBACK_URI,
                Showing::Fallback,
                false
            ),
            LoadFailureAction::ShowWebKitError
        );
    }

    /// A crash must not reload the document a crash left on screen when that
    /// document is not one `view.reload()` can bring back.
    ///
    /// The fallback is loaded with `load_html(..., Some(FALLBACK_URI))`, so
    /// its URI is the synthetic `file:///fallback.html` with no file behind it:
    /// `view.reload()` re-requests that path, WebKit reports a load error, and
    /// the error page replaces the fallback. The error page and any page that
    /// left the allowed shell origin are not recovered by reloading them
    /// either — both have to go back to the configured shell URL.
    #[test]
    fn a_crash_reloads_the_fallback_from_its_embedded_html_and_nothing_else_from_a_uri() {
        // A shell document that is still on the allowed origin: an ordinary
        // reload.
        assert_eq!(crash_reload(Showing::Shell, true), Reload::InPlace);
        // The fallback: the embedded HTML under its synthetic base URI, never
        // `view.reload()` of that URI.
        assert_eq!(crash_reload(Showing::Fallback, true), Reload::LoadFallback);
        assert_eq!(crash_reload(Showing::Fallback, false), Reload::LoadFallback);
        // WebKit's own error page — whatever its URI reports — and a page that
        // navigated off the allowed shell origin: the configured shell URL
        // afresh.
        assert_eq!(crash_reload(Showing::ErrorPage, true), Reload::LoadShell);
        assert_eq!(crash_reload(Showing::ErrorPage, false), Reload::LoadShell);
        assert_eq!(crash_reload(Showing::Shell, false), Reload::LoadShell);
    }

    /// `shell.reload` brings the desktop back from every state it can be
    /// stranded in, not only from the fallback page.
    ///
    /// The origin gate used to make `shell.reload` a no-op whenever the page
    /// was not on the allowed origin — a remote page, or an error page that
    /// reports a refused URI — so the only way out was restarting the shell.
    /// The recovery is the configured shell URL, which `load` has already
    /// passed the origin policy for.
    #[test]
    fn shell_reload_recovers_from_the_fallback_the_error_page_and_a_foreign_origin() {
        // Ordinary case: the loaded shell page on its allowed origin is
        // reloaded, cache bypassed.
        assert_eq!(forced_reload(Showing::Shell, true), Reload::InPlace);
        // Fallback page: the real shell URL, never a reload of the fallback.
        assert_eq!(forced_reload(Showing::Fallback, true), Reload::LoadShell);
        assert_eq!(forced_reload(Showing::Fallback, false), Reload::LoadShell);
        // WebKit's error page: neither the failed URI nor a refusal.
        assert_eq!(forced_reload(Showing::ErrorPage, true), Reload::LoadShell);
        assert_eq!(forced_reload(Showing::ErrorPage, false), Reload::LoadShell);
        // A shell page that left the allowed origin is not reloaded either;
        // it is replaced by a fresh load of the configured URL.
        assert_eq!(forced_reload(Showing::Shell, false), Reload::LoadShell);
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

    /// Eight deaths over a week is a healthy shell, and must not add up to
    /// the crash limit — which is what the counters did before the window, so
    /// the shell eventually exited 88 and the compositor left the desktop
    /// blank for the rest of the session.
    #[test]
    fn deaths_a_window_apart_do_not_accumulate() {
        let start = std::time::Instant::now();
        let mut run = TerminationCounts::default();
        for day in 0..8u32 {
            let at = start + std::time::Duration::from_secs(u64::from(day) * 86_400);
            run.died(at);
            assert_eq!(
                run.crash(),
                1,
                "day {day}: a death after a day up begins a new run"
            );
        }
    }

    /// …while a burst still adds up to the limit, including one that arrives
    /// just inside the window of the death before it.
    #[test]
    fn deaths_inside_the_window_accumulate_to_the_limit() {
        let start = std::time::Instant::now();
        let mut run = TerminationCounts::default();
        run.died(start);
        assert_eq!(run.crash(), 1);
        run.died(start + std::time::Duration::from_secs(1));
        assert_eq!(run.crash(), 2);
        run.died(start + std::time::Duration::from_secs(2));
        assert_eq!(run.crash(), WEB_PROCESS_CRASH_LIMIT);
        // A second short of a full window: still the same run, so still
        // counted, and still past the limit.
        run.died(start + STABLE_WINDOW - std::time::Duration::from_secs(1));
        assert_eq!(run.crash(), WEB_PROCESS_CRASH_LIMIT + 1);
    }

    /// The degraded reloads are a budget for the same run, so the quiet spell
    /// that ends one gives the shell all of them back.
    #[test]
    fn a_quiet_window_gives_the_degraded_reloads_back() {
        let start = std::time::Instant::now();
        let mut run = TerminationCounts::default();
        for spent in 1..=DEGRADED_RELOAD_LIMIT {
            run.died(start);
            assert_eq!(run.slow_reload(), spent);
        }
        assert_eq!(run.slow_reload(), DEGRADED_RELOAD_LIMIT + 1);

        // A death a full window after the last one starts over: the death
        // count is back to one and the slow reloads to none.
        assert_eq!(run.died(start + STABLE_WINDOW), 1);
        assert_eq!(run.slow_reloads, 0);
        assert_eq!(run.slow_reload(), 1);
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

    /// A `shell.reload` is the one event that cannot be dropped behind a full
    /// inbound queue: the queue is full exactly when the UI is busy with the
    /// layout or reload that asked for it, and losing it leaves the page stale.
    /// Ordinary events still drop; the reload waits for a slot behind them.
    #[test]
    fn a_full_queue_keeps_a_reload_instead_of_dropping_it() {
        let (tx, rx) = async_channel::bounded::<Line>(1);
        assert!(forward_line(&tx, Line::Event("one".into())));
        assert!(!forward_line(&tx, Line::Event("two".into())));

        let drainer = std::thread::spawn(move || {
            // Consume the event filling the queue, freeing the slot so the
            // blocked reload can land, then hand the reload back.
            let _ = rx.recv_blocking();
            match rx.recv_blocking() {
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

    /// The decision for one death of a shell that is *not* degraded, with the
    /// run's counters, so the assertions below read as the reason they are
    /// about rather than as a signature.
    ///
    /// Every call is dated to the instant it is made: these tests are about
    /// the reason and the counts, and a burst of deaths within microseconds is
    /// exactly the "no quiet spell between them" case. The window itself is
    /// tested on its own above.
    fn died(
        reason: webkit6::WebProcessTerminationReason,
        counts: &mut TerminationCounts,
    ) -> TerminationAction {
        termination_action(reason, counts, false, std::time::Instant::now())
    }

    #[test]
    fn a_termination_by_api_is_neither_a_crash_nor_a_reload() {
        use webkit6::WebProcessTerminationReason::TerminatedByApi;

        // Something asked for the web process to go — WebKit does exactly this
        // when the view is being destroyed. Counting it as a crash spends a
        // budget that is meant for faults, and *acting* on it is worse: a
        // reload spawns a web process into a shell that is on its way out, and
        // exiting 87 asks the compositor to start the shell again just as the
        // session is being torn down.
        let mut counts = TerminationCounts::default();
        for _ in 0..8 {
            assert_eq!(
                died(TerminatedByApi, &mut counts),
                TerminationAction::Ignore,
                "an API termination was treated as something to recover from"
            );
        }
        // And it costs nothing: no crash, no slow reload, nothing to report.
        assert_eq!(counts, TerminationCounts::default());
    }

    #[test]
    fn an_exceeded_memory_limit_is_backed_off_instead_of_respawned_at_once() {
        use webkit6::WebProcessTerminationReason::ExceededMemoryLimit;

        // A page that ate the limit loads the same page in the web process
        // spawned for it, so reloading at once is how one memory hog becomes a
        // spawn storm. It is not a renderer fault either: exiting 87 asks for
        // WebKit's DMA-BUF renderer to be turned off, which does nothing for a
        // page that ran out of memory.
        let mut counts = TerminationCounts::default();
        assert_eq!(
            died(ExceededMemoryLimit, &mut counts),
            TerminationAction::ReloadAfter(DEGRADED_RELOAD_BACKOFF),
            "the first memory-limit death was respawned immediately"
        );
        assert_eq!(
            died(ExceededMemoryLimit, &mut counts),
            TerminationAction::ReloadAfter(DEGRADED_RELOAD_BACKOFF * 2),
            "the second memory-limit death was not spaced out either"
        );
        // The ladder is finite: it stretches out and then stops, rather than
        // spawning a process per death for as long as the session lives.
        for attempt in 3..=DEGRADED_RELOAD_LIMIT {
            let action = died(ExceededMemoryLimit, &mut counts);
            assert!(
                matches!(action, TerminationAction::ReloadAfter(_)),
                "reload {attempt} of {DEGRADED_RELOAD_LIMIT} turned into {action:?}"
            );
        }
        assert_eq!(
            died(ExceededMemoryLimit, &mut counts),
            TerminationAction::Exit(DEGRADED_EXHAUSTED),
            "the reload ladder never ran out"
        );
        // None of it touched the renderer-crash budget, so a real crash after
        // a run of memory deaths still gets the exit-87 remedy.
        assert_eq!(counts.crashes, 0);

        // And the same is true of a degraded shell: a memory death is never the
        // renderer fault, so exit 87 is not in this reason's future at all.
        let mut degraded_counts = TerminationCounts::default();
        for _ in 0..DEGRADED_RELOAD_LIMIT {
            assert!(matches!(
                termination_action(
                    ExceededMemoryLimit,
                    &mut degraded_counts,
                    true,
                    std::time::Instant::now()
                ),
                TerminationAction::ReloadAfter(_)
            ));
        }
        assert_eq!(
            termination_action(
                ExceededMemoryLimit,
                &mut degraded_counts,
                true,
                std::time::Instant::now()
            ),
            TerminationAction::Exit(DEGRADED_EXHAUSTED)
        );
    }

    #[test]
    fn three_renderer_crashes_ask_for_the_renderer_to_be_turned_off() {
        use webkit6::WebProcessTerminationReason::Crashed;

        // The behaviour the exit code exists for, unchanged: two crashes are a
        // mishap, the third is a renderer fault the compositor is told about.
        let mut counts = TerminationCounts::default();
        assert_eq!(died(Crashed, &mut counts), TerminationAction::ReloadNow);
        assert_eq!(died(Crashed, &mut counts), TerminationAction::ReloadNow);
        assert_eq!(
            died(Crashed, &mut counts),
            TerminationAction::Exit(RETRY_WITHOUT_DMABUF)
        );
        assert_eq!(counts.crashes, WEB_PROCESS_CRASH_LIMIT);

        // Past the budget with WebKit still holding its renderer on, the answer
        // stays the same ask: there is no slower ladder to spend while the
        // renderer this process blamed is still in use.
        let mut kept = TerminationCounts {
            crashes: WEB_PROCESS_CRASH_LIMIT + 1,
            slow_reloads: 3,
            ..TerminationCounts::default()
        };
        assert_eq!(
            termination_action(Crashed, &mut kept, false, std::time::Instant::now()),
            TerminationAction::Exit(RETRY_WITHOUT_DMABUF)
        );
        assert_eq!(kept.slow_reloads, 3, "the exit-87 ask spent slow reloads");
    }

    #[test]
    fn a_degraded_shell_spreads_its_last_tries_out_and_then_stops() {
        use webkit6::WebProcessTerminationReason::Crashed;

        let mut counts = TerminationCounts::default();
        let degraded_died = |counts: &mut TerminationCounts| {
            termination_action(Crashed, counts, true, std::time::Instant::now())
        };

        assert_eq!(degraded_died(&mut counts), TerminationAction::ReloadNow);
        assert_eq!(degraded_died(&mut counts), TerminationAction::ReloadNow);

        let waits: Vec<std::time::Duration> = (0..DEGRADED_RELOAD_LIMIT)
            .map(|_| match degraded_died(&mut counts) {
                TerminationAction::ReloadAfter(delay) => delay,
                other => panic!("a degraded reload became {other:?} before the limit"),
            })
            .collect();
        assert_eq!(
            waits,
            vec![
                DEGRADED_RELOAD_BACKOFF,
                DEGRADED_RELOAD_BACKOFF * 2,
                DEGRADED_RELOAD_BACKOFF * 4,
                DEGRADED_RELOAD_BACKOFF * 8,
                DEGRADED_RELOAD_BACKOFF * 16,
            ],
            "the degraded waits no longer double"
        );

        assert_eq!(
            degraded_died(&mut counts),
            TerminationAction::Exit(DEGRADED_EXHAUSTED)
        );
        // …and it stays given up if it is somehow asked again, rather than
        // wrapping back into another round of reloads.
        counts.slow_reloads = DEGRADED_RELOAD_LIMIT + 7;
        assert_eq!(
            degraded_died(&mut counts),
            TerminationAction::Exit(DEGRADED_EXHAUSTED)
        );
    }

    /// A document that records what it is handed and holds the answer until
    /// the test tells it to — the way WebKit answers: after `deliver` has
    /// returned, when the evaluation completes. `answers` holds one entry per
    /// pending delivery, in delivery order: `None` is a document that took the
    /// event, `Some` is one that refused it and reports why. Past the end every
    /// delivery answers `Ok`.
    ///
    /// Holding the answerer (rather than calling it inline) is what puts the
    /// drain's deferred paths — a refusal that requeues an event a whole
    /// queue has moved on behind, a second commit landing while a delivery
    /// is in flight — within reach of a failing test. An inline answer folds
    /// those interleavings away before they can be observed.
    type Answers =
        std::rc::Rc<std::cell::RefCell<std::collections::VecDeque<Option<&'static str>>>>;

    #[derive(Clone)]
    struct Recording {
        seen: std::rc::Rc<std::cell::RefCell<Vec<String>>>,
        answers: Answers,
        /// The answerers of deliveries the document has not answered yet,
        /// oldest first. A clone's deliveries queue here too, so a test can
        /// answer a delivery through any handle — including one a resumed
        /// pass is holding.
        pending: std::rc::Rc<std::cell::RefCell<std::collections::VecDeque<Answerer>>>,
    }

    impl Recording {
        fn new(seen: std::rc::Rc<std::cell::RefCell<Vec<String>>>, answers: Answers) -> Self {
            Self {
                seen,
                answers,
                pending: std::rc::Rc::default(),
            }
        }

        /// Answer the oldest delivery still in flight, with the answer the
        /// document gives it: `Ok` when it took the event, `Err` with the
        /// reason when it refused it. Panics when nothing is in flight, so a
        /// test that answers out of turn fails at the answer rather than
        /// silently answering a delivery it never made.
        fn answer_oldest(&self, answer: Answer) {
            let done = self
                .pending
                .borrow_mut()
                .pop_front()
                .expect("a delivery in flight to answer");
            done(answer);
        }

        /// How many deliveries are still waiting for the document to answer.
        fn in_flight(&self) -> usize {
            self.pending.borrow().len()
        }
    }

    impl Page for Recording {
        fn deliver(&self, json: &str, done: Answerer) -> bool {
            self.seen.borrow_mut().push(json.to_string());
            // The answer is scripted per delivery but delivered later: the
            // `done` sits in `pending` until the test answers it.
            let refused = self.answers.borrow_mut().pop_front().flatten();
            let done = Box::new(move |_: Answer| {
                done(match refused {
                    Some(reason) => Err(reason.to_string()),
                    None => Ok(()),
                })
            });
            self.pending.borrow_mut().push_back(done);
            true
        }
    }

    /// A document the outbound origin gate will not hand anything to.
    #[derive(Clone)]
    struct OffOrigin;

    impl Page for OffOrigin {
        fn deliver(&self, _json: &str, _done: Answerer) -> bool {
            false
        }
    }

    /// A document that records what it is handed but does not answer until
    /// the test tells it to — the way `evaluate_javascript` answers after
    /// `deliver` has returned. Where `Recording`'s held answer is scripted
    /// per delivery, this one's is whatever the test answers with.
    #[derive(Clone)]
    struct Pending {
        seen: std::rc::Rc<std::cell::RefCell<Vec<String>>>,
        callbacks: std::rc::Rc<std::cell::RefCell<std::collections::VecDeque<Answerer>>>,
    }

    impl Pending {
        fn new(seen: std::rc::Rc<std::cell::RefCell<Vec<String>>>) -> Self {
            Self {
                seen,
                callbacks: std::rc::Rc::new(std::cell::RefCell::new(
                    std::collections::VecDeque::new(),
                )),
            }
        }

        /// Answer the oldest in-flight delivery.
        fn answer_next(&self, answer: Answer) {
            let done = self
                .callbacks
                .borrow_mut()
                .pop_front()
                .expect("a delivery in flight");
            done(answer);
        }
    }

    impl Page for Pending {
        fn deliver(&self, json: &str, done: Answerer) -> bool {
            self.seen.borrow_mut().push(json.to_string());
            self.callbacks.borrow_mut().push_back(done);
            true
        }
    }

    fn queued(events: &[&str]) -> std::rc::Rc<std::cell::RefCell<EventQueue>> {
        let queue = std::rc::Rc::new(std::cell::RefCell::new(EventQueue::new(8)));
        for event in events {
            queue.borrow_mut().push((*event).to_string());
        }
        queue
    }

    /// A loaded-page flag for the drain tests that are not about a reload
    /// closing the gate.
    fn loaded_flag() -> std::rc::Rc<std::cell::Cell<bool>> {
        std::rc::Rc::new(std::cell::Cell::new(true))
    }

    /// What is still queued, in arrival order, without spending it: the queue
    /// only hands events out through `pop`, so they go back the way they came.
    fn contents(queue: &std::rc::Rc<std::cell::RefCell<EventQueue>>) -> Vec<String> {
        let mut queue = queue.borrow_mut();
        let items: Vec<String> = std::iter::from_fn(|| queue.pop()).collect();
        for item in items.iter().rev() {
            queue.requeue(item.clone());
        }
        items
    }

    /// The drain hands the queue over one event at a time, oldest first, and
    /// stops at the end of it.
    #[test]
    fn the_drain_hands_the_queue_to_the_page_in_arrival_order() {
        let queue = queued(&["view.added", "view.focused", "output.layout"]);
        let seen = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let page = Recording::new(seen.clone(), Answers::default());

        drain_queue(
            page.clone(),
            &queue,
            &Rc::new(Drain::default()),
            &loaded_flag(),
        );

        // One at a time: the second event is not handed over until the
        // document has answered for the first, which is what keeps a document
        // that goes away mid-drain from having taken events it never saw
        // (see the refusal test below).
        assert_eq!(*seen.borrow(), ["view.added"]);
        assert_eq!(page.in_flight(), 1);
        page.answer_oldest(Ok(()));
        assert_eq!(*seen.borrow(), ["view.added", "view.focused"]);
        page.answer_oldest(Ok(()));
        assert_eq!(
            *seen.borrow(),
            ["view.added", "view.focused", "output.layout"]
        );
        page.answer_oldest(Ok(()));

        assert!(queue.borrow().is_empty());
        assert_eq!(queue.borrow_mut().take_dropped(), 0);
        assert_eq!(page.in_flight(), 0);
    }

    /// A reload that starts while the drain's delivery is in flight closes the
    /// load gate (`LoadEvent::Started`). The origin gate stays open for an
    /// in-place reload, so the drain has to consult the loaded flag itself:
    /// otherwise it pops the next event and evaluates it into the document
    /// being thrown away, and the navigation drops it. The queued events wait
    /// for the reloaded document's commit and then go in arrival order.
    #[test]
    fn a_reload_closes_the_gate_mid_drain_and_the_backlog_waits() {
        let queue = queued(&["first", "second"]);
        let seen = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let page = Pending::new(seen.clone());
        let drain = std::rc::Rc::new(Drain::default());
        let loaded = loaded_flag();

        // The commit opened the page and started the drain: "first" is in
        // flight and "second" is still queued behind its answer.
        drain_queue(page.clone(), &queue, &drain, &loaded);
        assert_eq!(*seen.borrow(), ["first"]);

        // The reload starts before the first delivery answers.
        loaded.set(false);
        page.answer_next(Ok(()));

        assert_eq!(
            *seen.borrow(),
            ["first"],
            "the drain delivered a queued event into the document a reload is replacing"
        );
        assert_eq!(
            contents(&queue),
            ["second"],
            "the event behind the in-flight one must wait for the committed document"
        );
        assert!(!drain.is_active(), "the pass ended when the gate closed");

        // The reloaded document commits and opens the gate: the backlog is
        // handed over in arrival order, not lost and not reordered.
        loaded.set(true);
        drain_queue(page.clone(), &queue, &drain, &loaded);
        assert_eq!(*seen.borrow(), ["first", "second"]);
        page.answer_next(Ok(()));
        assert!(queue.borrow().is_empty());
        assert!(!drain.is_active());
    }

    /// The failure this fixes: a document that goes away under the drain must
    /// not take the events it had not been handed with it. They stay queued, in
    /// arrival order, and the next commit resumes where the drain stopped.
    #[test]
    fn a_refused_delivery_keeps_the_events_the_drain_had_not_reached() {
        let queue = queued(&["first", "second", "third"]);
        let seen = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        // The document takes "first", then goes away under "second".
        let answers: Answers =
            std::rc::Rc::new(std::cell::RefCell::new(std::collections::VecDeque::from([
                None,
                Some("the document went away"),
            ])));
        let refusing = Recording::new(seen.clone(), answers);

        drain_queue(
            refusing.clone(),
            &queue,
            &Rc::new(Drain::default()),
            &loaded_flag(),
        );

        // "first" is in flight and unanswered; "third" has not been handed
        // over at all — the drain waits on the answer before the next event.
        assert_eq!(*seen.borrow(), ["first"]);
        assert_eq!(contents(&queue), ["second", "third"]);
        refusing.answer_oldest(Ok(()));

        assert_eq!(*seen.borrow(), ["first", "second"]);
        // "second" is now in flight; "third" still waits behind its answer.
        assert_eq!(refusing.in_flight(), 1);
        assert_eq!(contents(&queue), ["third"]);
        refusing.answer_oldest(Err("the document went away".into()));

        assert_eq!(
            contents(&queue),
            ["second", "third"],
            "the refused event and everything behind it are still the document's"
        );
        assert_eq!(
            queue.borrow_mut().take_dropped(),
            0,
            "a retry is not a shed event"
        );

        // The document that comes back takes them, in the order they arrived.
        let recovered = Recording::new(seen.clone(), Answers::default());
        drain_queue(
            recovered.clone(),
            &queue,
            &Rc::new(Drain::default()),
            &loaded_flag(),
        );

        assert_eq!(*seen.borrow(), ["first", "second", "second"]);
        recovered.answer_oldest(Ok(()));
        assert_eq!(*seen.borrow(), ["first", "second", "second", "third"]);
        recovered.answer_oldest(Ok(()));

        assert!(
            queue.borrow().is_empty(),
            "the next commit resumes where the drain stopped"
        );
        assert_eq!(recovered.in_flight(), 0);
    }

    /// An event the outbound origin gate would not attempt is put back too:
    /// nothing is shed by a delivery that never happened, and the gate refusing
    /// one event refuses the whole queue, so the drain stops after it.
    #[test]
    fn a_document_outside_the_shell_origin_keeps_the_queue() {
        let queue = queued(&["first", "second"]);

        drain_queue(
            OffOrigin,
            &queue,
            &Rc::new(Drain::default()),
            &loaded_flag(),
        );

        assert_eq!(queue.borrow().len(), 2);
        assert_eq!(queue.borrow_mut().take_dropped(), 0);
        assert_eq!(contents(&queue), ["first", "second"]);
    }

    /// A commit that lands while a delivery is still in flight does not start
    /// a second pass — the [`Drain`] claim turns it away and remembers it —
    /// but the running pass honours it when it ends. So when the in-flight
    /// delivery is refused, its event goes back at the front, ahead of the
    /// backlog still queued behind it, and the remembered commit restarts
    /// the pass on that event rather than leaving it queued behind live
    /// events handed over directly.
    ///
    /// The second commit rides the same `Recording` handle, so the restarted
    /// pass's deliveries come through the same `seen`/`pending` the test
    /// answers oldest first — the refusal and the restart it triggers are
    /// the interleaving this pins.
    #[test]
    fn a_turned_away_commit_restarts_the_drain_on_the_event_a_refusal_requeued() {
        let queue = queued(&["first", "second", "third"]);
        let seen = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let answers: Answers =
            std::rc::Rc::new(std::cell::RefCell::new(std::collections::VecDeque::from([
                None,
                Some("the document went away"),
            ])));
        let page = Recording::new(seen.clone(), answers);
        let drain = std::rc::Rc::new(Drain::default());

        // The first commit starts a pass; the document was handed "first"
        // and has not answered yet.
        drain_queue(page.clone(), &queue, &drain, &loaded_flag());
        assert_eq!(*seen.borrow(), ["first"]);
        assert_eq!(page.in_flight(), 1);

        // A second commit lands while "first" is in flight. The claim turns
        // it away — no parallel pass, so "second" is not handed over yet —
        // and remembers it for the running pass's ending.
        drain_queue(page.clone(), &queue, &drain, &loaded_flag());
        assert_eq!(*seen.borrow(), ["first"]);
        assert_eq!(page.in_flight(), 1);
        assert_eq!(contents(&queue), ["second", "third"]);

        // "first" is taken, so the pass advances to "second". That delivery
        // is then refused: its event goes back at the front, ahead of
        // "third", and the pass ending hands the remembered commit back —
        // the restarted pass pops "second" again at once, in the same call
        // that refused it, ahead of everything queued behind it.
        page.answer_oldest(Ok(()));
        assert_eq!(*seen.borrow(), ["first", "second"]);
        assert_eq!(page.in_flight(), 1);
        page.answer_oldest(Err("the document went away".into()));
        assert_eq!(
            *seen.borrow(),
            ["first", "second", "second"],
            "the restarted pass hands over the requeued event first"
        );
        assert_eq!(
            queue.borrow_mut().take_dropped(),
            0,
            "a retry is not a shed event"
        );

        // The restarted pass has "second" in flight; answering it lets the
        // pass finish the queue. A document that skipped the requeued event
        // would leave it behind a pass that believed the queue was drained.
        page.answer_oldest(Ok(()));
        assert_eq!(
            *seen.borrow(),
            ["first", "second", "second", "third"],
            "the restarted pass goes on to the events behind the requeued one"
        );
        page.answer_oldest(Ok(()));

        assert!(queue.borrow().is_empty());
        assert_eq!(page.in_flight(), 0);
    }

    /// A commit that arrives while the first pass is still waiting on the
    /// document must not hand the next event to it in parallel: the older
    /// pass would then have its refusal requeued behind an event the new
    /// pass already delivered, inverting arrival order.
    #[test]
    fn a_second_commit_does_not_start_a_parallel_drain() {
        let queue = queued(&["first", "second", "third"]);
        let seen = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let pending = Pending::new(seen.clone());
        let drain = std::rc::Rc::new(Drain::default());

        // The first commit starts a drain; the document was handed "first"
        // and has not answered yet.
        drain_queue(pending.clone(), &queue, &drain, &loaded_flag());
        assert_eq!(*seen.borrow(), ["first"]);

        // A second commit (a reload whose first commit is this document again)
        // used to start a parallel pass here, handing over "second" while
        // "first" was still in flight.
        drain_queue(pending.clone(), &queue, &drain, &loaded_flag());
        assert_eq!(
            *seen.borrow(),
            ["first"],
            "the second commit started a parallel delivery",
        );

        // The older pass is refused, and its event goes back. The commit that
        // was turned away while it ran starts a fresh pass, which pops that
        // first event again — to the same view, now carrying the document
        // that committed, which is the one `pending` records for.
        pending.answer_next(Err("the document went away".into()));
        assert_eq!(
            *seen.borrow(),
            ["first", "first"],
            "the remembered commit restarts the pass, oldest first",
        );

        // It has not answered yet; when it does, the pass runs to the end of
        // the queue in arrival order.
        pending.answer_next(Ok(()));
        pending.answer_next(Ok(()));
        pending.answer_next(Ok(()));
        assert_eq!(
            *seen.borrow(),
            ["first", "first", "second", "third"],
            "the resumed pass hands over the backlog in arrival order"
        );
        assert!(queue.borrow().is_empty());
    }

    /// The live path has the same two outcomes as the queue: a loaded document
    /// is handed the event, and anything it never attempts — not loaded yet,
    /// or loaded but off the shell origin — waits in arrival order instead of
    /// being dropped on the floor.
    #[test]
    fn a_live_event_the_page_does_not_attempt_is_queued_not_dropped() {
        // Loaded but off-origin: `post` returns false without attempting the
        // delivery, so the event must join the queue behind whatever is
        // already waiting, and a page back inside the shell's origin gets it
        // from the next drain.
        let queue = queued(&["queued"]);
        let seen = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));

        deliver_live(
            &OffOrigin,
            &queue,
            true,
            &Rc::new(Drain::default()),
            "live".into(),
        );
        assert_eq!(
            contents(&queue),
            ["queued", "live"],
            "a not-attempted live event queues in arrival order"
        );
        assert_eq!(
            queue.borrow_mut().take_dropped(),
            0,
            "a retry is not a shed event"
        );

        let page = Recording::new(seen.clone(), Answers::default());
        drain_queue(
            page.clone(),
            &queue,
            &Rc::new(Drain::default()),
            &loaded_flag(),
        );
        // One at a time: "queued" is in flight until the document answers.
        assert_eq!(*seen.borrow(), ["queued"]);
        page.answer_oldest(Ok(()));
        assert_eq!(*seen.borrow(), ["queued", "live"]);
        page.answer_oldest(Ok(()));
        assert!(queue.borrow().is_empty());
    }

    /// Before the page has committed, a live event is queued without ever
    /// reaching the page — the pre-load path, unchanged.
    #[test]
    fn a_live_event_before_the_page_commits_is_queued() {
        let queue = queued(&[]);
        let seen = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let page = Recording::new(seen.clone(), Answers::default());

        deliver_live(
            &page,
            &queue,
            false,
            &Rc::new(Drain::default()),
            "early".into(),
        );

        assert!(
            seen.borrow().is_empty(),
            "nothing reaches an uncommitted page"
        );
        assert_eq!(contents(&queue), ["early"]);
    }

    /// A loaded, on-origin document takes the live event directly and the
    /// queue is left alone — when nothing older is still queued or in flight.
    #[test]
    fn a_live_event_reaches_a_loaded_page_without_queueing() {
        let queue = queued(&[]);
        let seen = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let page = Recording::new(seen.clone(), Answers::default());

        deliver_live(
            &page,
            &queue,
            true,
            &Rc::new(Drain::default()),
            "live".into(),
        );

        assert_eq!(*seen.borrow(), ["live"]);
        assert!(queue.borrow().is_empty());
    }

    /// An attempted delivery the document refused is not a not-attempted
    /// one: the document was handed it, so it stays dropped and logged rather
    /// than being retried by a later drain.
    #[test]
    fn an_attempted_live_delivery_the_page_refused_is_not_requeued() {
        let queue = queued(&[]);
        let seen = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let answers: Answers =
            std::rc::Rc::new(std::cell::RefCell::new(std::collections::VecDeque::from([
                Some("the document went away"),
            ])));
        let page = Recording::new(seen.clone(), answers);

        deliver_live(
            &page,
            &queue,
            true,
            &Rc::new(Drain::default()),
            "live".into(),
        );

        assert_eq!(*seen.borrow(), ["live"]);
        assert!(
            queue.borrow().is_empty(),
            "an attempted delivery stays dropped, only a not-attempted one queues"
        );
    }

    /// The failure `deliver_live` used to have during a drain: `loaded` turns
    /// true on the commit that *starts* the drain, and the drain hands events
    /// over one asynchronous answer at a time. A live compositor event landing
    /// in that window was evaluated directly into the page, overtaking every
    /// older event the drain had not reached yet.
    ///
    /// It joins the back of the queue instead, and the pass in flight hands it
    /// over after the events that arrived before it.
    #[test]
    fn a_live_event_during_an_active_drain_waits_behind_the_queued_events() {
        let queue = queued(&["first", "second"]);
        let seen = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let page = Pending::new(seen.clone());
        let drain = std::rc::Rc::new(Drain::default());

        // The commit launched the drain: "first" is in flight, "second" is
        // still queued behind its answer, and `loaded` is already true.
        drain_queue(page.clone(), &queue, &drain, &loaded_flag());
        assert_eq!(*seen.borrow(), ["first"]);
        assert!(drain.is_active());

        deliver_live(&page, &queue, true, &drain, "live".into());
        assert_eq!(
            *seen.borrow(),
            ["first"],
            "the live event overtook the events the drain had not reached"
        );
        assert_eq!(contents(&queue), ["second", "live"]);

        // One answer per event, oldest first, with the live event last.
        page.answer_next(Ok(()));
        assert_eq!(*seen.borrow(), ["first", "second"]);
        page.answer_next(Ok(()));
        assert_eq!(*seen.borrow(), ["first", "second", "live"]);
        page.answer_next(Ok(()));

        assert!(queue.borrow().is_empty());
        assert!(
            !drain.is_active(),
            "the pass ended when it ran out of events to hand over"
        );

        // With the pass over and nothing queued, the next live event goes
        // straight in again rather than waiting for a commit.
        deliver_live(&page, &queue, true, &drain, "later".into());
        assert_eq!(
            *seen.borrow(),
            ["first", "second", "live", "later"],
            "a live event after the drain finished still goes directly"
        );
    }

    /// A live event that lands while a drain's last delivery is refused, with
    /// no commit to restart the pass, must wait behind the requeued event and
    /// the rest of the backlog: `loaded` is still true until the replacement
    /// document starts, and evaluating the newer event ahead of the older ones
    /// would invert arrival order once the commit's drain requeued them.
    #[test]
    fn a_live_event_waits_behind_a_queue_a_refusal_left_behind() {
        let queue = queued(&["first", "second"]);
        let seen = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let page = Pending::new(seen.clone());
        let drain = std::rc::Rc::new(Drain::default());

        drain_queue(page.clone(), &queue, &drain, &loaded_flag());
        assert_eq!(*seen.borrow(), ["first"]);

        // The document went away under "first": it is requeued, the pass
        // ends, and the queue holds both older events with no pass running.
        page.answer_next(Err("the document went away".into()));
        assert!(!drain.is_active());
        assert_eq!(contents(&queue), ["first", "second"]);

        // A live event now must not be delivered directly: it arrived after
        // both queued events and belongs behind them.
        deliver_live(&page, &queue, true, &drain, "live".into());
        assert_eq!(
            *seen.borrow(),
            ["first"],
            "the live event jumped a queue a refusal left behind"
        );
        assert_eq!(contents(&queue), ["first", "second", "live"]);

        // The replacement document commits: the whole backlog, including the
        // live event, is handed over in arrival order.
        drain_queue(page.clone(), &queue, &drain, &loaded_flag());
        assert_eq!(*seen.borrow(), ["first", "first"]);
        page.answer_next(Ok(()));
        assert_eq!(*seen.borrow(), ["first", "first", "second"]);
        page.answer_next(Ok(()));
        assert_eq!(*seen.borrow(), ["first", "first", "second", "live"]);
        page.answer_next(Ok(()));
        assert!(queue.borrow().is_empty());
        assert!(!drain.is_active());
    }

    #[test]
    fn the_degraded_backoff_doubles_from_one_second_and_stops_at_the_cap() {
        // 1s, 2s, 4s, 8s, 16s: five tries spread over about half a minute
        // instead of a spawn storm.
        assert_eq!(degraded_backoff(1), std::time::Duration::from_secs(1));
        assert_eq!(degraded_backoff(2), std::time::Duration::from_secs(2));
        assert_eq!(degraded_backoff(3), std::time::Duration::from_secs(4));
        assert_eq!(degraded_backoff(4), std::time::Duration::from_secs(8));
        assert_eq!(degraded_backoff(5), std::time::Duration::from_secs(16));
        // The cap is what the doubling is clamped to rather than left to run;
        // the sixth wait would be 32s uncapped.
        assert_eq!(degraded_backoff(6), DEGRADED_RELOAD_CAP);
        assert_eq!(degraded_backoff(64), DEGRADED_RELOAD_CAP);
        // An attempt is one-based, so zero is not a real wait: it answers with
        // the first one rather than panicking or counting down.
        assert_eq!(degraded_backoff(0), DEGRADED_RELOAD_BACKOFF);
        // A shift past the width of the factor saturates into the cap instead
        // of panicking, which is what keeps a raised limit from being a crash
        // in the crash handler.
        assert_eq!(degraded_backoff(u32::MAX), DEGRADED_RELOAD_CAP);
    }

    /// Only one back-off test at a time may drive the default main context:
    /// `timeout_add_seconds_local` acquires it, and two tests spinning it
    /// concurrently would fight over that ownership.
    static TIMER_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// Run the default main context until `done` holds, failing after five
    /// seconds: the one-second back-off these tests arm is the slowest thing
    /// being counted, its one-second granularity included.
    fn spin_until(mut done: impl FnMut() -> bool) {
        let context = gtk::glib::MainContext::default();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !done() {
            assert!(
                std::time::Instant::now() < deadline,
                "the armed reload never fired"
            );
            context.iteration(false);
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
    }

    /// Run the default main context for `duration`: long enough that a
    /// one-second timer, granularity and all, had its chance to fire.
    fn spin_for(duration: std::time::Duration) {
        let context = gtk::glib::MainContext::default();
        let deadline = std::time::Instant::now() + duration;
        while std::time::Instant::now() < deadline {
            context.iteration(false);
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
    }

    /// The failure this fixes, from the compositor side: a `shell.reload`
    /// landing during the wait starts the very load the timer was counting
    /// down to, and the stale timer then reloads over a page that was coming
    /// up fine — a second web process spawned over it, and crash budget
    /// spent on a death that never happened. Superseding must mean the
    /// pending reload never fires at all.
    #[test]
    fn a_superseded_backoff_reload_never_fires() {
        let _guard = TIMER_TEST_LOCK.lock().expect("the timer-test lock");
        let pending = Rc::new(PendingReload::new());
        let fired = Rc::new(std::cell::Cell::new(0u32));
        pending.arm(std::time::Duration::from_secs(1), {
            let fired = fired.clone();
            move || fired.set(fired.get() + 1)
        });
        assert!(pending.is_pending());

        pending.cancel();
        assert!(!pending.is_pending());

        spin_for(std::time::Duration::from_millis(2_500));
        assert_eq!(fired.get(), 0, "the cancelled timer fired anyway");
    }

    /// …and from the crash side: a second death during the wait used to arm
    /// a second timer beside the first, so the stale one fired early —
    /// before its own back-off had run — and reloaded over the page the
    /// second death was waiting out. Arming a new back-off must replace the
    /// pending one, not run alongside it.
    #[test]
    fn a_second_backoff_replaces_the_first_instead_of_reloading_twice() {
        let _guard = TIMER_TEST_LOCK.lock().expect("the timer-test lock");
        let pending = Rc::new(PendingReload::new());
        let first = Rc::new(std::cell::Cell::new(0u32));
        let second = Rc::new(std::cell::Cell::new(0u32));
        pending.arm(std::time::Duration::from_secs(1), {
            let first = first.clone();
            move || first.set(first.get() + 1)
        });
        pending.arm(std::time::Duration::from_secs(1), {
            let second = second.clone();
            move || second.set(second.get() + 1)
        });

        spin_until(|| second.get() == 1);
        spin_for(std::time::Duration::from_millis(200));
        assert_eq!(first.get(), 0, "the superseded timer fired too");
        assert!(!pending.is_pending(), "a fired timer is still pending");
    }
}
