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
use serde_json::Value;

use viewport_shell_bridge::cdp::{CdpSession, CdpSink};
use viewport_shell_bridge::{
    extra_args_env, init_tracing, DocumentGuard, Line, Options, PrivateDir, DEFAULT_QUEUE_LIMIT,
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

impl CdpSink for Browser {
    fn send(&mut self, message: &Value) -> Result<()> {
        Browser::send(self, message)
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

    let mut session = CdpSession::new();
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
                const MAX_CDP_MESSAGE: usize = 64 << 20;
                let mut file = std::fs::File::from(read);
                let mut pending = Vec::new();
                let mut discarding = false;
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
}
