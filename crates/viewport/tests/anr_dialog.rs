// SPDX-License-Identifier: GPL-3.0-or-later
//
// misc:enable_anr_dialog — a window that stops answering is asked about, can be
// waited on, can recover by itself, and can be force-quit.
//
// The compositor pings each mapped xdg window on a timer; a client that does
// not pong within the deadline is flagged and the shell sent `view.anr`. This
// is a real client that deliberately ignores the ping, driven through all
// three answers the dialog has:
//
//   * `wait` — the window is left running, and the dialog comes down with the
//     flag. The ping it was already sent is still outstanding at Smithay, so
//     answering it is what lets the round start over: a window that answers
//     once and goes quiet again is asked about again, and is not resolved.
//   * a pong after the deadline — the window answers the ping it was given
//     after the fact, which is `view.anr_resolved`: the message the shell
//     hides the dialog with when a window recovers on its own.
//   * `quit` — Smithay's `unresponsive`, the xdg_wm_base error, and the
//     client's connection gone.
//
// Beside it, a second client maps two windows and answers every ping for the
// whole run. Smithay anchors a pending ping to the client, not the window, and
// `anr_pong` only clears that client's views — so its pongs must never stand in
// for the silent window's, and its second window must not be accused just
// because the ping for it was refused as already pending on a client that is
// already being pinged.
//
// Being flagged does not take the window out of the shell's view either: the
// dialog it raised belongs to the compositor's state, so the test asks
// `view.query` — what a reloaded shell does — and expects the dialog replayed,
// because the page that asked did not exist when it was first raised.
//
// The waits are the ANR deadline itself — several seconds each — so this is a
// slow test by nature, not by accident.
//
// harness = false: one binary, re-exec'd as the shell through
// VIEWPORT_SHELL_BIN (it maps a toplevel and pongs like a good client), or run
// as the test, whose window does not pong.

mod common;

use common::Compositor;
use std::ffi::OsStr;
use std::os::fd::{AsRawFd, BorrowedFd, FromRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::time::{Duration, Instant};
use wayland_client::backend::WaylandError;
use wayland_client::protocol::{
    wl_buffer, wl_compositor, wl_registry, wl_shm, wl_shm_pool, wl_surface,
};
use wayland_client::{delegate_noop, Connection, Dispatch, EventQueue, QueueHandle};
use wayland_protocols::xdg::shell::client::{xdg_surface, xdg_toplevel, xdg_wm_base};

/// The compositor's deadline for a pong (`crates/viewport/src/anr.rs`): five
/// seconds, at a ping a second.
const ANR_TIMEOUT: Duration = Duration::from_secs(5);

/// A flag lands on the ping round after the deadline passes, not on it, so a
/// wait for one covers the deadline, the round that sees it, and room for a
/// loaded machine to be late. The wait ends on the event, so the slack costs
/// nothing when the flag is prompt.
const FLAGGED_WITHIN: Duration = Duration::from_secs(ANR_TIMEOUT.as_secs() + 5);

fn main() {
    if std::env::var_os("VIEWPORT_TEST_ANR_SHELL").is_some() {
        shell_mode();
    } else {
        test_mode();
    }
}

struct Paint {
    buffer: wl_buffer::WlBuffer,
    _fd: OwnedFd,
}

#[derive(Default)]
struct Client {
    compositor: Option<wl_compositor::WlCompositor>,
    shm: Option<wl_shm::WlShm>,
    wm_base: Option<xdg_wm_base::XdgWmBase>,
    paints: Vec<Paint>,
    configured: bool,
    closed: bool,
    /// Answer each ping the moment it arrives: a client that is working. That
    /// difference is the whole experiment — the silent window leaves this off
    /// and the ping is held instead, so the test can answer it *late*.
    pong: bool,
    /// How many pings arrived at all: a window the compositor never pinged
    /// proves nothing about pongs, so the answering client checks this.
    pings: u32,
    /// Pings held back for a late answer, oldest first.
    held: Vec<u32>,
}

impl Client {
    /// Answer every ping held back so far.
    ///
    /// Called once the compositor has already flagged the window — a flagged
    /// window is not pinged again, so answering the ping it was given before
    /// the deadline is the only way a window with a dialog up can take it
    /// down.
    fn answer_held_pings(&mut self) {
        let Some(wm_base) = self.wm_base.clone() else {
            return;
        };
        for serial in std::mem::take(&mut self.held) {
            wm_base.pong(serial);
        }
    }
}

impl Dispatch<wl_registry::WlRegistry, ()> for Client {
    fn event(
        state: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        let wl_registry::Event::Global {
            name,
            interface,
            version,
        } = event
        else {
            return;
        };
        match interface.as_str() {
            "wl_compositor" => state.compositor = Some(registry.bind(name, version.min(6), qh, ())),
            "wl_shm" => state.shm = Some(registry.bind(name, version.min(1), qh, ())),
            "xdg_wm_base" => state.wm_base = Some(registry.bind(name, version.min(6), qh, ())),
            _ => {}
        }
    }
}

delegate_noop!(Client: ignore wl_compositor::WlCompositor);
delegate_noop!(Client: ignore wl_shm::WlShm);
delegate_noop!(Client: ignore wl_shm_pool::WlShmPool);
delegate_noop!(Client: ignore wl_surface::WlSurface);
delegate_noop!(Client: ignore wl_buffer::WlBuffer);

impl Dispatch<xdg_wm_base::XdgWmBase, ()> for Client {
    fn event(
        state: &mut Self,
        wm_base: &xdg_wm_base::XdgWmBase,
        event: xdg_wm_base::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let xdg_wm_base::Event::Ping { serial } = event {
            state.pings += 1;
            if state.pong {
                wm_base.pong(serial);
            } else {
                state.held.push(serial);
            }
        }
    }
}

impl Dispatch<xdg_surface::XdgSurface, ()> for Client {
    fn event(
        state: &mut Self,
        surface: &xdg_surface::XdgSurface,
        event: xdg_surface::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let xdg_surface::Event::Configure { serial } = event {
            surface.ack_configure(serial);
            state.configured = true;
        }
    }
}

impl Dispatch<xdg_toplevel::XdgToplevel, ()> for Client {
    fn event(
        state: &mut Self,
        _: &xdg_toplevel::XdgToplevel,
        event: xdg_toplevel::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let xdg_toplevel::Event::Close = event {
            state.closed = true;
        }
    }
}

fn paint(shm: &wl_shm::WlShm, w: i32, h: i32, color: u32, qh: &QueueHandle<Client>) -> Paint {
    let name = b"viewport-anr\0";
    let fd = unsafe { libc::memfd_create(name.as_ptr() as *const libc::c_char, 0) };
    assert!(fd >= 0, "memfd_create failed");
    let fd = unsafe { OwnedFd::from_raw_fd(fd) };
    let stride = w as usize * 4;
    let size = stride * h as usize;
    assert_eq!(
        unsafe { libc::ftruncate(fd.as_raw_fd(), size as libc::off_t) },
        0
    );
    let pixels: Vec<u32> = vec![color; w as usize * h as usize];
    let bytes =
        unsafe { std::slice::from_raw_parts(pixels.as_ptr() as *const u8, pixels.len() * 4) };
    let mut written = 0usize;
    while written < bytes.len() {
        let n = unsafe {
            libc::pwrite(
                fd.as_raw_fd(),
                bytes[written..].as_ptr() as *const libc::c_void,
                bytes.len() - written,
                written as libc::off_t,
            )
        };
        assert!(n > 0, "pwrite failed");
        written += n as usize;
    }
    let pool = shm.create_pool(
        unsafe { BorrowedFd::borrow_raw(fd.as_raw_fd()) },
        size as i32,
        qh,
        (),
    );
    let buffer = pool.create_buffer(0, w, h, stride as i32, wl_shm::Format::Argb8888, qh, ());
    pool.destroy();
    Paint { buffer, _fd: fd }
}

fn make_window(client: &mut Client, queue: &mut EventQueue<Client>, app_id: &str, w: i32, h: i32) {
    let qh = queue.handle();
    let surface = client
        .compositor
        .as_ref()
        .expect("wl_compositor")
        .create_surface(&qh, ());
    let xdg = client
        .wm_base
        .as_ref()
        .expect("xdg_wm_base")
        .get_xdg_surface(&surface, &qh, ());
    let toplevel = xdg.get_toplevel(&qh, ());
    toplevel.set_app_id(app_id.to_owned());
    toplevel.set_title(app_id.to_owned());
    let paint = paint(client.shm.as_ref().expect("wl_shm"), w, h, 0xffa03030, &qh);
    surface.commit();
    client.configured = false;
    let deadline = Instant::now() + Duration::from_secs(5);
    while !client.configured && Instant::now() < deadline {
        queue.roundtrip(client).expect("initial configure");
    }
    assert!(client.configured, "{app_id} was never configured");
    surface.attach(Some(&paint.buffer), 0, 0);
    surface.commit();
    queue.roundtrip(client).expect("post-configure commit");
    client.paints.push(paint);
}

/// Read and dispatch without blocking. Returns false once the connection is
/// gone — a read error other than WouldBlock, or a dispatch error (the protocol
/// error a force quit posts).
fn pump(connection: &Connection, queue: &mut EventQueue<Client>, client: &mut Client) -> bool {
    if let Some(guard) = connection.prepare_read() {
        if let Err(err) = guard.read() {
            let empty =
                matches!(&err, WaylandError::Io(e) if e.kind() == std::io::ErrorKind::WouldBlock);
            if !empty {
                return false;
            }
        }
    }
    if queue.dispatch_pending(client).is_err() {
        return false;
    }
    connection.flush().is_ok()
}

/// A fresh connection with the globals bound, and a client that either answers
/// its pings or — as the window under test — does not.
fn connect_client(
    display: &str,
    runtime: &OsStr,
    pong: bool,
) -> (Connection, EventQueue<Client>, Client) {
    let connection = Connection::from_socket(
        UnixStream::connect(PathBuf::from(runtime).join(display)).expect("Wayland socket"),
    )
    .expect("Wayland connection");
    let mut queue = connection.new_event_queue();
    let qh = queue.handle();
    connection.display().get_registry(&qh, ());
    let mut client = Client {
        pong,
        ..Default::default()
    };
    queue.roundtrip(&mut client).expect("globals");
    (connection, queue, client)
}

/// Pump the client and read the shell's IPC until an event of `kind` names
/// `id`, or `within` passes.
///
/// A connection that dies answers `false` too: a caller waiting on a message
/// that had to arrive first is in the same place either way.
fn wait_for_event(
    ipc: &mut common::Client,
    connection: &Connection,
    queue: &mut EventQueue<Client>,
    client: &mut Client,
    kind: &str,
    id: u64,
    within: Duration,
) -> bool {
    let deadline = Instant::now() + within;
    while Instant::now() < deadline {
        if !pump(connection, queue, client) {
            return false;
        }
        for message in ipc.drain(Duration::from_millis(100)) {
            if message["type"] == kind && message["id"].as_u64() == Some(id) {
                return true;
            }
        }
    }
    false
}

/// The next thing the compositor says about `id` — `view.anr` or
/// `view.anr_resolved` — by type name, or `None` if it says nothing.
///
/// Which of the two arrives is the answer after `wait`: a flag that came down
/// is followed either by silence (the dialog was left up for ever) or by a
/// fresh `view.anr` from the next round, while a `view.anr_resolved` would mean
/// the shell was told to hide a card that had already gone.
fn next_anr_event(
    ipc: &mut common::Client,
    connection: &Connection,
    queue: &mut EventQueue<Client>,
    client: &mut Client,
    id: u64,
    within: Duration,
) -> Option<String> {
    let deadline = Instant::now() + within;
    while Instant::now() < deadline {
        if !pump(connection, queue, client) {
            return None;
        }
        for message in ipc.drain(Duration::from_millis(100)) {
            let kind = message["type"].as_str().unwrap_or_default();
            let ours = message["id"].as_u64() == Some(id);
            if ours && matches!(kind, "view.anr" | "view.anr_resolved") {
                return Some(kind.to_owned());
            }
        }
    }
    None
}

/// Pump for `within` and say whether the connection lived through it.
///
/// The only thing that may take it down is the protocol error a force quit
/// posts, which is what makes "still here after a second and a half" the
/// assertion that `wait` left the window alone.
fn survives(
    connection: &Connection,
    queue: &mut EventQueue<Client>,
    client: &mut Client,
    within: Duration,
) -> bool {
    let deadline = Instant::now() + within;
    while Instant::now() < deadline {
        if !pump(connection, queue, client) {
            return false;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    true
}

fn shell_mode() {
    let connection = Connection::connect_to_env().expect("the shell's WAYLAND_SOCKET");
    let mut queue = connection.new_event_queue();
    let qh = queue.handle();
    connection.display().get_registry(&qh, ());
    let mut client = Client {
        pong: true,
        ..Default::default()
    };
    queue.roundtrip(&mut client).expect("globals");
    make_window(&mut client, &mut queue, "anr-shell", 1920, 1080);
    while !client.closed && pump(&connection, &mut queue, &mut client) {
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// The ids of these views, collected in one pass: a drain that stopped at the
/// first `view.added` would have already read and dropped the others.
fn view_ids_for(ipc: &mut common::Client, app_ids: &[&str]) -> Vec<u64> {
    let mut found: Vec<Option<u64>> = vec![None; app_ids.len()];
    let deadline = Instant::now() + Duration::from_secs(10);
    while found.iter().any(Option::is_none) {
        assert!(Instant::now() < deadline, "no view.added for {app_ids:?}");
        for message in ipc.drain(Duration::from_millis(200)) {
            if message["type"] != "view.added" {
                continue;
            }
            for (slot, app_id) in app_ids.iter().enumerate() {
                if message["app_id"] == *app_id {
                    found[slot] = message["id"].as_u64();
                }
            }
        }
    }
    found.into_iter().map(|id| id.expect("view id")).collect()
}

fn view_id_for(ipc: &mut common::Client, app_id: &str) -> u64 {
    view_ids_for(ipc, &[app_id])[0]
}

/// A connection of this test's own, with the globals bound.
fn wayland_client(compositor: &common::Compositor) -> (Connection, EventQueue<Client>, Client) {
    let display = compositor
        .wayland_display()
        .expect("the compositor never announced a Wayland display");
    let runtime = std::env::var_os("XDG_RUNTIME_DIR").expect("XDG_RUNTIME_DIR");
    let connection = Connection::from_socket(
        UnixStream::connect(PathBuf::from(runtime).join(display)).expect("Wayland socket"),
    )
    .expect("Wayland connection");
    let mut queue = connection.new_event_queue();
    let qh = queue.handle();
    connection.display().get_registry(&qh, ());
    let mut client = Client::default();
    queue.roundtrip(&mut client).expect("globals");
    (connection, queue, client)
}

/// One client, two windows, neither of them answering.
///
/// The ping belongs to the client, not the window: Smithay keeps one pending
/// ping per `ShellClient` and refuses a second with `PingAlreadyPending`. So
/// this pair must be asked about once — through one of the two windows, the
/// same one each round — and when the dialog is answered "wait", the client
/// must be asked about again rather than never. On a per-window round the
/// second window's ping is refused every round, the refusals are dropped on
/// the floor, and after one "wait" nothing is ever asked again.
fn a_client_with_two_windows_is_asked_about_once(
    compositor: &common::Compositor,
    ipc: &mut common::Client,
) {
    let (connection, mut queue, mut client) = wayland_client(compositor);
    make_window(&mut client, &mut queue, "stuck-pair-a", 300, 200);
    make_window(&mut client, &mut queue, "stuck-pair-b", 300, 200);
    let ids = view_ids_for(ipc, &["stuck-pair-a", "stuck-pair-b"]);
    for (slot, id) in ids.iter().enumerate() {
        let x = 100 + 400 * slot as i64;
        ipc.send(&format!(
            r#"{{"type":"view.layout","id":{id},"x":{x},"y":100,"width":300,"height":200}}"#
        ));
    }

    let deadline = Instant::now() + Duration::from_secs(12);
    let mut first: Option<u64> = None;
    let mut second_window_flagged = false;
    while Instant::now() < deadline && first.is_none() {
        pump(&connection, &mut queue, &mut client);
        for message in ipc.drain(Duration::from_millis(100)) {
            if message["type"] != "view.anr" {
                continue;
            }
            let id = message["id"].as_u64().expect("view id");
            if !ids.contains(&id) {
                continue;
            }
            match first {
                Some(flagged) if flagged != id => second_window_flagged = true,
                Some(_) => {}
                None => first = Some(id),
            }
        }
    }
    let first = first.unwrap_or_else(|| {
        panic!(
            "neither window of the two-window client was flagged:\n{}",
            compositor.log()
        )
    });
    assert!(
        !second_window_flagged,
        "one client owes one pong, so it gets one dialog:\n{}",
        compositor.log()
    );
    println!("ok: one client with two windows is flagged once");

    // "Wait" is not "stop asking": the pong is still outstanding, so the next
    // round has to find the ping it already has instead of sending one that
    // will be refused and remembered as nothing.
    ipc.send(&format!(
        r#"{{"type":"view.anr_resolve","id":{first},"action":"wait"}}"#
    ));
    let deadline = Instant::now() + Duration::from_secs(12);
    let mut asked_again = false;
    while Instant::now() < deadline && !asked_again {
        pump(&connection, &mut queue, &mut client);
        for message in ipc.drain(Duration::from_millis(100)) {
            if message["type"] == "view.anr"
                && message["id"].as_u64().is_some_and(|id| ids.contains(&id))
            {
                asked_again = true;
            }
        }
    }
    assert!(
        asked_again,
        "a client answered wait was never asked about again:\n{}",
        compositor.log()
    );
    println!("ok: a client answered wait is asked about again");
}

fn test_mode() {
    let exe = std::env::current_exe().expect("current exe");
    let compositor = Compositor::builder("anr-dialog")
        .prefix("viewport-anr-dialog")
        .env("VIEWPORT_SHELL_BIN", &exe)
        .env("VIEWPORT_TEST_ANR_SHELL", "1")
        .env("VIEWPORT_LOG", "viewport=debug")
        .start();
    assert!(
        compositor.saw("shell 0: configuring it to", Duration::from_secs(10)),
        "the fake shell never mapped:\n{}",
        compositor.log()
    );

    let display = compositor
        .wayland_display()
        .expect("the compositor never announced a Wayland display");
    let runtime = std::env::var_os("XDG_RUNTIME_DIR").expect("XDG_RUNTIME_DIR");

    let mut ipc = compositor.connect();

    // A second client that answers its pings, mapped twice, for as long as the
    // run lasts. Two windows on one connection is the case Smithay's per-client
    // pending ping makes interesting: only one of them can be waiting at a
    // time, and the round must not turn the refusal into a dialog.
    let (aconnection, mut aqueue, mut aclient) = connect_client(&display, &runtime, true);
    make_window(&mut aclient, &mut aqueue, "answering-one", 400, 300);
    let answering_one = view_id_for(&mut ipc, "answering-one");
    make_window(&mut aclient, &mut aqueue, "answering-two", 400, 300);
    let answering_two = view_id_for(&mut ipc, "answering-two");
    for (at, view) in [answering_one, answering_two].into_iter().enumerate() {
        ipc.send(&format!(
            r#"{{"type":"view.layout","id":{view},"x":{},"y":100,"width":400,"height":300}}"#,
            100 + 500 * at
        ));
    }
    // Answering them is all this client is for, and it has to keep doing it
    // while the deadlines below pass: a pong that stopped arriving would
    // otherwise be indistinguishable from one that arrived for the wrong
    // client.
    let answering = std::thread::spawn(move || {
        // Two deadlines: long enough that a window which was going to be
        // flagged for being pinged has been, and for the round to come back to
        // it twice.
        let deadline = Instant::now() + Duration::from_secs(ANR_TIMEOUT.as_secs() * 2 + 2);
        while Instant::now() < deadline {
            assert!(
                pump(&aconnection, &mut aqueue, &mut aclient),
                "the answering client's connection died"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(
            aclient.pings > 0,
            "the compositor never pinged the answering client, so its pongs proved nothing"
        );
    });

    // The stuck window: it never pongs, and never answers a ping at all until
    // the test says so.
    let (connection, mut queue, mut client) = connect_client(&display, &runtime, false);

    make_window(&mut client, &mut queue, "stuck-window", 400, 300);
    let id = view_id_for(&mut ipc, "stuck-window");
    ipc.send(&format!(
        r#"{{"type":"view.layout","id":{id},"x":100,"y":100,"width":400,"height":300}}"#
    ));
    ipc.send(&format!(r#"{{"type":"view.focus","id":{id}}}"#));
    assert_eq!(ipc.expect("view.focused")["id"].as_u64(), Some(id));

    // 1. The first deadline passes with no pong, and the shell is told.
    assert!(
        wait_for_event(
            &mut ipc,
            &connection,
            &mut queue,
            &mut client,
            "view.anr",
            id,
            FLAGGED_WITHIN
        ),
        "the silent window was never flagged as not responding:\n{}",
        compositor.log()
    );
    println!("ok: a window that does not pong is flagged view.anr");

    // The dialog has to survive the page that raised it, too. `view.query` is
    // what a reloaded shell sends, and the reply has to carry the flag: the
    // window is still not answering, and the new page never saw the first
    // `view.anr`.
    let _ = ipc.drain(Duration::from_millis(200));
    ipc.send(r#"{"type":"view.query"}"#);
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut replayed = false;
    while Instant::now() < deadline && !replayed {
        pump(&connection, &mut queue, &mut client);
        for message in ipc.drain(Duration::from_millis(100)) {
            if message["type"] == "view.anr" && message["id"].as_u64() == Some(id) {
                replayed = true;
            }
        }
    }
    assert!(
        replayed,
        "view.query did not replay the still-flagged window, so a reloaded shell loses the dialog:\n{}",
        compositor.log()
    );
    println!("ok: view.query replays the dialog of a still-flagged window");

    // 2. `wait`: the window is left running — the difference from `quit`, and
    // the one thing a user choosing it is asking for.
    ipc.send(&format!(
        r#"{{"type":"view.anr_resolve","id":{id},"action":"wait"}}"#
    ));
    assert!(
        survives(
            &connection,
            &mut queue,
            &mut client,
            Duration::from_millis(1500)
        ),
        "the wait action must leave the window running:\n{}",
        compositor.log()
    );
    // The flag came down with the dialog, so the ping that was already
    // outstanding must resolve nothing — there is no card left to hide. That
    // pong does clear the ping at Smithay, which is what lets the round start
    // over: the window answered once and went quiet again, so the next round
    // flags it anew, and a `view.anr_resolved` here would be the bug.
    client.answer_held_pings();
    assert_eq!(
        next_anr_event(
            &mut ipc,
            &connection,
            &mut queue,
            &mut client,
            id,
            FLAGGED_WITHIN
        )
        .as_deref(),
        Some("view.anr"),
        "after \"wait\" the window must be asked about again once it answers, and never resolved:\n{}",
        compositor.log()
    );
    println!("ok: the wait action leaves the window running and the next round asks again");

    // 3. A pong after the deadline. The window has a dialog up and answers the
    // ping it was given before it: that is `view.anr_resolved`, the message the
    // shell takes the dialog down with.
    client.answer_held_pings();
    assert_eq!(
        next_anr_event(
            &mut ipc,
            &connection,
            &mut queue,
            &mut client,
            id,
            FLAGGED_WITHIN
        )
        .as_deref(),
        Some("view.anr_resolved"),
        "a pong that arrives after the deadline must take the dialog down:\n{}",
        compositor.log()
    );
    println!("ok: a late pong resolves the dialog");

    // 4. `quit` — the answer the first version of this test was the only one to
    // exercise: Smithay posts the xdg_wm_base unresponsive error and the
    // client's connection dies.
    assert!(
        wait_for_event(
            &mut ipc,
            &connection,
            &mut queue,
            &mut client,
            "view.anr",
            id,
            FLAGGED_WITHIN
        ),
        "the window that answered and went quiet again was never flagged:\n{}",
        compositor.log()
    );
    ipc.send(&format!(
        r#"{{"type":"view.anr_resolve","id":{id},"action":"quit"}}"#
    ));
    assert!(
        !survives(&connection, &mut queue, &mut client, Duration::from_secs(5)),
        "force quit did not disconnect the silent client:\n{}",
        compositor.log()
    );
    println!("ok: force quit disconnects the silent client");

    // Nothing but the silent window was flagged, ever: the answering client's
    // pongs are its own client's, and its second window is not accused because
    // its ping had to be refused. The log line is what the flag is announced
    // on, so this is the same statement as "the shell was never asked twice".
    let log = compositor.log();
    let flagged: Vec<&str> = log
        .lines()
        .filter(|line| line.contains("is not responding to ping"))
        .collect();
    assert!(
        !flagged.is_empty(),
        "the silent window was never reported as not responding:\n{log}"
    );
    for line in flagged {
        assert!(
            line.contains(&format!("view {id} is not responding")),
            "only the silent window {id} may be flagged; this line is not it: {line}"
        );
    }
    // The thread's own assertions ride on its panic: re-raise it here rather
    // than lose it to a join error.
    if let Err(panic) = answering.join() {
        std::panic::resume_unwind(panic);
    }
    println!("ok: a client that answers its pings is never flagged, one window or two");

    // And the same per-client rule from the other side: one client with two
    // windows that *both* stop answering gets one dialog, and a "wait" leaves
    // it asked about again rather than dropped from the watch.
    a_client_with_two_windows_is_asked_about_once(&compositor, &mut ipc);
}
