// SPDX-License-Identifier: MIT
//
// The shell, out of process, rendered by servoshell.
//
// Servo is not a package. It is a cargo dependency — an rlib, in a language
// with no stable ABI — so an embedding compiles the engine, which is what
// `viewport-shell-servo` does and what it costs. This crate is the other half
// of that trade: nixpkgs *does* ship a `servo` package, it installs a browser
// called `servoshell`, and a browser can be started as a child process and
// spoken to. Nothing here compiles a line of Servo, and this crate builds in
// seconds on a machine that has never had one.
//
// It is the same arrangement `chromium` has against `cef`, one engine over:
//
//     linked          driven
//     cef             chromium
//     servo           servoshell
//
// Everything outside the bridge is the WebKitGTK backend's, unchanged. The
// window is an ordinary Wayland client on the connection the compositor made
// and handed over, so it is drawn under every window, gets every click that
// misses one, and is paced by `wl_surface::frame`. See
// `crates/viewport/src/shell_client.rs`.
//
// ## The bridge, and why it is an HTTP server
//
// The `chromium` backend drives a browser over the DevTools protocol, and
// `cef` calls the same protocol through a library. Servo has two comparable
// surfaces and neither is a good bet here:
//
// * Its devtools server speaks the Firefox remote debugging protocol, whose
//   actor layout is Servo's own partial implementation and moves between
//   releases. A backend written against it is a backend that breaks when the
//   installed `servoshell` changes.
//
// * Its WebDriver server is well tested — it is what runs WPT — but a
//   WebDriver session executes one command at a time, so a long poll for
//   outbound messages is a session that cannot also deliver inbound ones.
//
// Both are TCP ports on the machine, so neither buys the isolation that made
// `--remote-debugging-pipe` worth insisting on for Chromium.
//
// What servoshell does offer is `--userscripts DIR`, which injects a script
// into every page before the page's own scripts run. That is enough to build
// the bridge out of the web platform itself: the script defines
// `window.__viewport_send` as a `fetch` at a server in *this* process, and
// long-polls the same server for events to dispatch. `viewport_ipc::js`
// supplies both ends of the shape the shell was written against —
// `BRIDGE_SHIM` hangs `window.webkit.messageHandlers.viewport` on the sender,
// and the inbound half is the same `CustomEvent('viewport')` every other
// backend delivers. `data/shell/*.js` needs no edit.
//
// The server is a `TcpListener` on 127.0.0.1 with an ephemeral port, and every
// request carries a token read from `/dev/urandom` at startup and known only
// to the injected script. That matters: what this server can do is drive the
// desktop. Loopback alone is not an access control on a multi-user machine —
// the token is.

mod http;
mod queue;
mod script;

use std::net::{Ipv4Addr, TcpListener};
use std::path::Path;
use std::process::{Child, Command};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{anyhow, Context as _, Result};
use viewport_shell_bridge::{extra_args_env, init_tracing, random_hex, Line, Options};

use crate::http::{serve, Bridge};
use crate::queue::{Item, Queue};
use crate::script::{bridge_script, ScriptDir};

/// How often the main thread looks at the child it started.
const CHILD_POLL: Duration = Duration::from_millis(200);

/// How long servoshell is given to exit on `SIGTERM` before it is killed.
///
/// Servo's own exit path is not fast and not always quiet — a run that is cut
/// off mid-teardown has been seen to fault in its exit handlers — so this is
/// long enough for the ordinary case and short enough that a wedged engine
/// does not hold up the compositor's quit.
const TERM_GRACE: Duration = Duration::from_millis(1500);

/// How often a stopping child is looked at within that grace.
const TERM_POLL: Duration = Duration::from_millis(20);

/// Set from a signal handler when this process is asked to stop.
///
/// The compositor closing the control socket is the ordinary end of a session
/// and needs none of this. A signal is the other way it can arrive — and
/// without a handler the default action ends this process where it stands,
/// leaving servoshell running with nothing left to stop it and a Wayland
/// connection that is about to break. So the signal is turned into the same
/// end-of-session the socket produces.
static STOPPING: AtomicBool = AtomicBool::new(false);

/// SAFETY: a single relaxed store to a `static` and nothing else, which is
/// async-signal-safe. Everything that acts on it runs on the main thread.
extern "C" fn on_stop_signal(_signal: libc::c_int) {
    STOPPING.store(true, Ordering::Relaxed);
}

/// Ask for `SIGTERM` and `SIGINT` rather than dying of them.
fn catch_stop_signals() {
    for signal in [libc::SIGTERM, libc::SIGINT] {
        // SAFETY: installing a handler that does nothing but store a flag.
        unsafe { libc::signal(signal, on_stop_signal as *const () as libc::sighandler_t) };
    }
}

/// Where the browser is.
fn servoshell_binary() -> String {
    std::env::var("VIEWPORT_SERVOSHELL_BIN").unwrap_or_else(|_| "servoshell".to_owned())
}

fn main() -> Result<()> {
    init_tracing();

    catch_stop_signals();

    let args: Vec<String> = std::env::args().collect();
    let options = Options::parse_checked(&args)?;

    // Bound before the browser is started, because the port it is bound to is
    // baked into the script the browser is told to inject.
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).context("binding the bridge")?;
    let port = listener
        .local_addr()
        .context("asking which port the bridge got")?
        .port();
    let token = random_hex(16).context("reading a token for the bridge")?;

    let queue = Arc::new(Queue::new());

    // The compositor first: a page that loaded before this connection existed
    // would send its first messages into a socket nobody had opened.
    let out = {
        let queue = queue.clone();
        viewport_shell_bridge::connect(&options.socket, move |line| match line {
            Line::Event(json) => {
                if viewport_shell_bridge::is_reload(&json) {
                    // There is no engine handle here to call `reload` on, so
                    // the page reloads itself. The user script is injected
                    // again with it, which is what makes this survivable at
                    // all — the bridge is re-established by the same means it
                    // was established.
                    queue.push(Item::Reload);
                } else {
                    queue.push(Item::Event(json));
                }
            }
            Line::Closed => queue.close(),
        })?
    };

    let bridge = Arc::new(Bridge {
        queue: queue.clone(),
        token,
        out,
    });
    serve(listener, bridge.clone())?;

    let scripts = ScriptDir::write(&bridge_script(port, &bridge.token))?;
    let mut child = start(&options, scripts.path())?;

    let (status, asked_to_stop) = loop {
        if let Some(status) = child.try_wait().context("waiting for servoshell")? {
            break (status, false);
        }
        if queue.is_closed() {
            tracing::info!("the compositor closed the socket; stopping servoshell");
            break (stop(&mut child)?, true);
        }
        if STOPPING.load(Ordering::Relaxed) {
            tracing::info!("asked to stop; stopping servoshell");
            break (stop(&mut child)?, true);
        }
        std::thread::sleep(CHILD_POLL);
    };

    tracing::info!("servoshell exited: {status}");
    if child_failed(&status, asked_to_stop) {
        return Err(anyhow!("servoshell exited abnormally: {status}"));
    }
    Ok(())
}

/// Whether a finished servoshell means the shell failed.
///
/// A stop this process asked for — the compositor closed the control socket,
/// or a stop signal arrived — is the ordinary end of a session, whatever exit
/// or signal status it leaves behind. A child that ended on its own without
/// success crashed or refused to run, and must not be reported to the
/// compositor as a clean exit: this process's status is how it tells a shell
/// that finished from one that died.
fn child_failed(status: &std::process::ExitStatus, asked_to_stop: bool) -> bool {
    !asked_to_stop && !status.success()
}

/// Stop servoshell, and wait for it.
///
/// `SIGTERM` first, because `Child::kill` is `SIGKILL` and a browser killed
/// outright leaves its own children — content processes, its GPU process —
/// behind. The grace is bounded: a `SIGKILL` after [`TERM_GRACE`] is what
/// stops a wedged engine from outliving the session it was drawing.
fn stop(child: &mut Child) -> Result<std::process::ExitStatus> {
    if let Ok(pid) = i32::try_from(child.id()) {
        // SAFETY: `kill(2)` on this process's own child, which has not been
        // reaped — so the pid is still its own and cannot have been reused.
        unsafe { libc::kill(pid, libc::SIGTERM) };
    }

    let deadline = std::time::Instant::now() + TERM_GRACE;
    while std::time::Instant::now() < deadline {
        if let Some(status) = child.try_wait().context("waiting for servoshell")? {
            return Ok(status);
        }
        std::thread::sleep(TERM_POLL);
    }

    tracing::warn!("servoshell did not stop on SIGTERM; killing it");
    let _ = child.kill();
    child.wait().context("reaping servoshell")
}

/// Start the browser on the connection this process was handed.
///
/// The compositor's Wayland socket arrives here as `WAYLAND_SOCKET` with
/// close-on-exec already cleared, and is inherited untouched — which is what
/// makes the browser the shell rather than an ordinary client.
fn start(options: &Options, scripts: &Path) -> Result<Child> {
    let binary = servoshell_binary();
    let mut command = Command::new(&binary);
    // `--flag=value`, which is how servoshell's own help spells every one of
    // its options.
    command.arg(format!("--userscripts={}", scripts.display()));

    if options.inspector {
        // A port, because servoshell has no pipe transport. Loopback, and only
        // when asked for: this is the shell being worked on, not the shell
        // running a session.
        command.arg("--devtools=127.0.0.1:6080");
    }
    for extra in extra_args_env("VIEWPORT_SERVOSHELL_ARGS") {
        command.arg(extra);
    }
    // Last, and positional: everything after it would be read as another URL.
    command.arg(&options.url);

    let child = command
        .spawn()
        .with_context(|| format!("starting {binary}"))?;
    tracing::info!("started {binary} as pid {} on {}", child.id(), options.url);
    Ok(child)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn two_tokens_are_not_the_same_token() {
        let (first, second) = (
            random_hex(16).expect("urandom"),
            random_hex(16).expect("urandom"),
        );
        assert_eq!(first.len(), 32);
        assert_ne!(first, second);
    }

    /// A child that dies on its own without success is a failed shell; a stop
    /// this process asked for is the ordinary end of a session and exits 0.
    #[test]
    fn an_abnormal_child_exit_is_a_failure_but_a_requested_stop_is_not() {
        use std::os::unix::process::ExitStatusExt as _;

        let ok = std::process::ExitStatus::from_raw(0);
        let failed = std::process::ExitStatus::from_raw(3 << 8);
        let crashed = std::process::ExitStatus::from_raw(libc::SIGSEGV);
        let terminated = std::process::ExitStatus::from_raw(libc::SIGTERM);

        assert!(!child_failed(&ok, false));
        assert!(child_failed(&failed, false));
        assert!(child_failed(&crashed, false));
        // The SIGTERM `stop` sent is not the shell failing.
        assert!(!child_failed(&terminated, true));
        assert!(!child_failed(&failed, true));
    }
}
