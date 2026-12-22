// SPDX-License-Identifier: GPL-3.0-or-later
//
// Letting go of an X11 client's interactive move leaves the compositor
// answering.
//
// An X client's own title bar asks the window manager to move it with
// `_NET_WM_MOVERESIZE` (the X11 twin of `xdg_toplevel.move`). The compositor
// replaces the press's implicit click grab with `ClientDragGrab`, forwards
// pointer motion as layout deltas, and ends the drag on the button release.
// That release runs inside Smithay's pointer grab lock; re-hit-testing the
// pointer there re-entered `PointerHandle::motion` and deadlocked the main
// thread — the same freeze the xdg-shell test covers, reached through
// Xwayland.
//
// This starts a real headless compositor with no shell, brings up Xwayland,
// maps a real X11 window with `tests/xwayland-drag-client.c`, places it over
// the control socket, injects the press/motion/release the control socket's
// `input.pointer` / `input.button` commands name, and asserts the shell is
// sent `layout.move.delta` and `layout.drag.end` and that `output.query`
// still answers afterwards. A deadlocked compositor never answers, so the
// test fails at the deadline instead of hanging.
//
// Skipped cleanly when libX11 or Xwayland is not installed, like the
// tests/xwayland-*.test.sh suites: the rest of the Rust suite deliberately
// builds without X11.

mod common;

use common::{Client, Compositor};
use std::io::{BufRead, BufReader};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};

const TITLE: &str = "Xwayland Drag Client";
const PATIENCE: Duration = Duration::from_secs(10);

struct XClient {
    child: Child,
    lines: Receiver<String>,
    seen: Vec<String>,
    dir: PathBuf,
}

impl XClient {
    /// Compile the C client from the tree and start it on `display`.
    fn start(display: &str) -> Self {
        let dir =
            std::env::temp_dir().join(format!("viewport-xwayland-drag-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("create the client directory");
        let binary = dir.join("xwayland-drag-client");
        let source = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../tests/xwayland-drag-client.c"
        );

        let flags = Command::new("pkg-config")
            .args(["--cflags", "--libs", "x11"])
            .output()
            .expect("run pkg-config");
        assert!(
            flags.status.success(),
            "pkg-config --exists x11 passed but --cflags --libs failed: {}",
            String::from_utf8_lossy(&flags.stderr)
        );
        let mut cc = Command::new("cc");
        cc.arg(source).arg("-o").arg(&binary);
        for flag in String::from_utf8_lossy(&flags.stdout).split_whitespace() {
            cc.arg(flag);
        }
        let compiled = cc.output().expect("run cc");
        assert!(
            compiled.status.success(),
            "the X client would not compile:\n{}\n{}",
            String::from_utf8_lossy(&compiled.stdout),
            String::from_utf8_lossy(&compiled.stderr)
        );

        let mut child = Command::new(&binary)
            .env("DISPLAY", display)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn xwayland-drag-client");

        let (tx, lines) = mpsc::channel();
        let stdout = child.stdout.take().expect("client stdout");
        let tx_out = tx.clone();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                let _ = tx_out.send(line);
            }
        });
        let stderr = child.stderr.take().expect("client stderr");
        let tx_err = tx.clone();
        std::thread::spawn(move || {
            let mut text = String::new();
            let mut reader = BufReader::new(stderr);
            loop {
                text.clear();
                match reader.read_line(&mut text) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        let _ = tx_err.send(format!("stderr: {}", text.trim_end()));
                    }
                }
            }
        });
        drop(tx);
        XClient {
            child,
            lines,
            seen: Vec::new(),
            dir,
        }
    }

    fn wait_for(&mut self, needle: &str, patience: Duration) -> bool {
        if self.seen.iter().any(|line| line.contains(needle)) {
            return true;
        }
        let deadline = Instant::now() + patience;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return false;
            }
            match self.lines.recv_timeout(left) {
                Ok(line) => {
                    let hit = line.contains(needle);
                    self.seen.push(line);
                    if hit {
                        return true;
                    }
                }
                Err(RecvTimeoutError::Timeout | RecvTimeoutError::Disconnected) => {
                    return false;
                }
            }
        }
    }

    fn transcript(&self) -> String {
        self.seen.join("\n")
    }
}

impl Drop for XClient {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// Why this machine cannot run the suite, if it cannot.
fn missing_dependency() -> Option<&'static str> {
    let have_x11 = Command::new("pkg-config")
        .args(["--exists", "x11"])
        .status()
        .map(|status| status.success())
        .unwrap_or(false);
    if !have_x11 {
        return Some("no libX11 (pkg-config x11) to build the X client against");
    }
    let have_xwayland = std::env::var_os("PATH")
        .map(|path| std::env::split_paths(&path).any(|dir| dir.join("Xwayland").is_file()))
        .unwrap_or(false);
    if !have_xwayland {
        return Some("no Xwayland for the compositor to spawn");
    }
    None
}

/// Wait for the compositor's Xwayland-ready line and return its `:N`
/// display, or `None` if the deadline passes.
fn wait_x11_display(compositor: &mut Compositor, patience: Duration) -> Option<String> {
    const READY: &str = "Xwayland ready on :";
    let deadline = Instant::now() + patience;
    while Instant::now() < deadline {
        if let Ok(Some(status)) = compositor.child.try_wait() {
            panic!(
                "the compositor exited before Xwayland was ready: {status}\n{}",
                compositor.log()
            );
        }
        let log = compositor.log();
        if let Some(at) = log.find(READY) {
            let rest = &log[at + READY.len()..];
            let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
            if !digits.is_empty() {
                return Some(format!(":{digits}"));
            }
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    None
}

fn view_id_for(
    ipc: &mut Client,
    compositor: &mut Compositor,
    title: &str,
    patience: Duration,
) -> u64 {
    let deadline = Instant::now() + patience;
    while Instant::now() < deadline {
        if let Ok(Some(status)) = compositor.child.try_wait() {
            panic!(
                "the compositor exited before announcing {title:?}: {status}\n{}",
                compositor.log()
            );
        }
        for message in ipc.drain(Duration::from_millis(100)) {
            if message["type"] == "view.added" && message["title"] == title {
                return message["id"].as_u64().expect("a view id");
            }
        }
    }
    panic!(
        "no view.added for {title:?} within {patience:?}\n{}",
        compositor.log()
    );
}

#[test]
fn releasing_an_xwayland_move_keeps_the_compositor_answering() {
    if let Some(reason) = missing_dependency() {
        eprintln!("skipped: {reason}");
        return;
    }

    let mut compositor = Compositor::builder("xwayland-drag-release")
        .prefix("viewport-xwayland-drag")
        .no_shell()
        .env("VIEWPORT_LOG", "viewport=debug")
        .start();
    let display = wait_x11_display(&mut compositor, PATIENCE)
        .unwrap_or_else(|| panic!("Xwayland never became ready:\n{}", compositor.log()));
    let mut ipc = compositor.connect();
    let mut xclient = XClient::start(&display);

    let id = view_id_for(&mut ipc, &mut compositor, TITLE, PATIENCE);
    assert!(
        xclient.wait_for("mapped", PATIENCE),
        "the X client never mapped:\n{}\n{}",
        xclient.transcript(),
        compositor.log()
    );

    // The window sits at (100, 100), 400x300 — the same placement the
    // xdg-shell drag test gives its window.
    ipc.send(&format!(
        r#"{{"type":"view.layout","id":{id},"x":100,"y":100,"width":400,"height":300}}"#
    ));
    ipc.send(&format!(r#"{{"type":"view.focus","id":{id}}}"#));
    assert_eq!(
        ipc.expect("view.focused")["id"].as_u64(),
        Some(id),
        "the X11 window was never focused"
    );

    // Park the pointer inside the window; Xwayland tells the X client when
    // the pointer has entered, which is our proof the placement landed.
    ipc.send(r#"{"type":"input.pointer","x":200.0,"y":150.0}"#);
    assert!(
        xclient.wait_for("enter", PATIENCE),
        "the pointer never entered the X11 window:\n{}\n{}",
        xclient.transcript(),
        compositor.log()
    );

    // Press: the X client receives the press and sends `_NET_WM_MOVERESIZE`
    // (Move, button 1) back to the window manager.
    ipc.send(r#"{"type":"input.button","button":272,"pressed":true}"#);
    assert!(
        xclient.wait_for("move-requested", PATIENCE),
        "the press never reached the X client or its move request never went out:\n{}\n{}",
        xclient.transcript(),
        compositor.log()
    );
    // Let the ClientMessage reach the XWM and install the drag grab before
    // the pointer moves. If it is still in flight the retry loop below
    // moves again and catches the drag on its next step.
    std::thread::sleep(Duration::from_millis(250));

    let mut saw_delta = false;
    let deadline = Instant::now() + PATIENCE;
    let mut x = 280.0_f64;
    while !saw_delta && Instant::now() < deadline {
        ipc.send(&format!(r#"{{"type":"input.pointer","x":{x},"y":200.0}}"#));
        for message in ipc.drain(Duration::from_millis(100)) {
            if message["type"] == "shell.command" && message["command"] == "layout.move.delta" {
                saw_delta = true;
                break;
            }
        }
        x += 10.0;
        if x > 460.0 {
            x = 220.0;
        }
    }
    assert!(
        saw_delta,
        "the interactive X11 move never sent a layout delta:\n{}\nclient:\n{}",
        compositor.log(),
        xclient.transcript()
    );

    // The release is the regression: it used to deadlock the main thread
    // inside the pointer grab's `unset`. The query after it only answers
    // if the main loop came back.
    ipc.send(r#"{"type":"input.button","button":272,"pressed":false}"#);
    ipc.send(r#"{"type":"output.query"}"#);
    let seen = ipc.until("output.layout");
    assert!(
        seen.iter()
            .any(|m| { m["type"] == "shell.command" && m["command"] == "layout.drag.end" }),
        "the release never ended the drag or never answered:\n{}\nclient:\n{}",
        compositor.log(),
        xclient.transcript()
    );
}
