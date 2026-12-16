// SPDX-License-Identifier: GPL-3.0-or-later
//
// Letting go of a client-requested interactive move leaves the compositor
// answering.
//
// A client's own title bar (Steam's, a toolkit's, a browser's) starts an
// interactive move with `xdg_toplevel.move` (or `_NET_WM_MOVERESIZE` under
// Xwayland) carrying the press serial. The compositor replaces the implicit
// click grab with `ClientDragGrab`, forwards the motion as layout deltas and
// ends the drag on the button release. That release runs inside Smithay's
// pointer grab lock; a pointer re-hit-test there (added when drags started
// re-aiming the pointer on release) re-entered `PointerHandle::motion` and
// deadlocked the compositor's main thread — the whole desktop froze.
//
// This starts a real headless compositor with no shell, maps a real Wayland
// client window by hand over the control socket, drives the interactive move
// with the same `input.pointer` / `input.button` injections a pointer device
// takes, and checks after the release that the compositor still answers
// `output.query`, that the shell is told `layout.drag.end`, and that pointer
// focus is back on the window under the cursor. A deadlocked compositor never
// answers `output.query`, so the test fails instead of hanging.

mod common;

use common::Compositor;
use std::os::fd::{AsRawFd, BorrowedFd, FromRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::time::{Duration, Instant};
use wayland_client::backend::WaylandError;
use wayland_client::protocol::{
    wl_buffer, wl_compositor, wl_pointer, wl_registry, wl_seat, wl_shm, wl_shm_pool, wl_surface,
};
use wayland_client::{delegate_noop, Connection, Dispatch, EventQueue, QueueHandle, WEnum};
use wayland_protocols::xdg::shell::client::{xdg_surface, xdg_toplevel, xdg_wm_base};

struct Paint {
    buffer: wl_buffer::WlBuffer,
    _fd: OwnedFd,
}

#[derive(Default)]
struct Client {
    compositor: Option<wl_compositor::WlCompositor>,
    shm: Option<wl_shm::WlShm>,
    wm_base: Option<xdg_wm_base::XdgWmBase>,
    seat: Option<wl_seat::WlSeat>,
    pointer: Option<wl_pointer::WlPointer>,
    toplevel: Option<xdg_toplevel::XdgToplevel>,
    configured: bool,
    closed: bool,
    entered: bool,
    pointer_pos: Option<(f64, f64)>,
    /// Set when the press reached the client and it asked to be moved.
    move_requested: bool,
    _windows: Vec<Paint>,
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
            "wl_seat" => {
                let seat: wl_seat::WlSeat = registry.bind(name, version.min(5), qh, ());
                state.pointer = Some(seat.get_pointer(qh, ()));
                state.seat = Some(seat);
            }
            _ => {}
        }
    }
}

delegate_noop!(Client: ignore wl_compositor::WlCompositor);
delegate_noop!(Client: ignore wl_shm::WlShm);
delegate_noop!(Client: ignore wl_shm_pool::WlShmPool);
delegate_noop!(Client: ignore wl_surface::WlSurface);
delegate_noop!(Client: ignore wl_buffer::WlBuffer);
delegate_noop!(Client: ignore wl_seat::WlSeat);

impl Dispatch<wl_pointer::WlPointer, ()> for Client {
    fn event(
        state: &mut Self,
        _: &wl_pointer::WlPointer,
        event: wl_pointer::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_pointer::Event::Enter {
                surface_x,
                surface_y,
                ..
            } => {
                state.entered = true;
                state.pointer_pos = Some((surface_x, surface_y));
            }
            wl_pointer::Event::Motion {
                surface_x,
                surface_y,
                ..
            } => {
                state.pointer_pos = Some((surface_x, surface_y));
            }
            wl_pointer::Event::Leave { .. } => {
                state.entered = false;
            }
            wl_pointer::Event::Button {
                serial,
                button: 0x110,
                state: WEnum::Value(wl_pointer::ButtonState::Pressed),
                ..
            } => {
                // What a title bar does on the press: hand the press serial
                // back as an interactive move request.
                state.move_requested = true;
                if let (Some(seat), Some(toplevel)) = (state.seat.as_ref(), state.toplevel.as_ref())
                {
                    toplevel._move(seat, serial);
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<xdg_wm_base::XdgWmBase, ()> for Client {
    fn event(
        _: &mut Self,
        wm_base: &xdg_wm_base::XdgWmBase,
        event: xdg_wm_base::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let xdg_wm_base::Event::Ping { serial } = event {
            wm_base.pong(serial);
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
    let name = b"viewport-drag-release\0";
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
    let paint = paint(client.shm.as_ref().expect("wl_shm"), w, h, 0xff30a050, &qh);
    surface.commit();
    client.configured = false;
    let deadline = Instant::now() + Duration::from_secs(10);
    while !client.configured && Instant::now() < deadline {
        queue.roundtrip(client).expect("initial configure");
    }
    assert!(client.configured, "{app_id} was never configured");
    surface.attach(Some(&paint.buffer), 0, 0);
    surface.commit();
    queue.roundtrip(client).expect("post-configure commit");
    client.toplevel = Some(toplevel);
    client._windows.push(paint);
}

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
    queue.dispatch_pending(client).expect("dispatch");
    connection.flush().is_ok()
}

/// Pump client events for a moment, then flush any request (like
/// `xdg_toplevel.move`) the handler queued.
fn pump_for(connection: &Connection, queue: &mut EventQueue<Client>, client: &mut Client, ms: u64) {
    let deadline = Instant::now() + Duration::from_millis(ms);
    while Instant::now() < deadline {
        assert!(pump(connection, queue, client), "client connection died");
        std::thread::sleep(Duration::from_millis(10));
    }
    connection.flush().expect("flush client requests");
}

fn view_id_for(ipc: &mut common::Client, app_id: &str) -> u64 {
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        for message in ipc.drain(Duration::from_millis(200)) {
            if message["type"] == "view.added" && message["app_id"] == app_id {
                return message["id"].as_u64().expect("view id");
            }
        }
    }
    panic!("no view.added for {app_id}");
}

#[test]
fn releasing_a_client_requested_move_keeps_the_compositor_answering() {
    let compositor = Compositor::builder("xdg-drag-release")
        .prefix("viewport-drag-release")
        .no_shell()
        .env("VIEWPORT_LOG", "viewport=debug")
        .start();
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
    assert!(client.pointer.is_some(), "the seat never offered a pointer");
    let mut ipc = compositor.connect();

    // The window sits at (100, 100), 400x300.
    make_window(&mut client, &mut queue, "drag-release", 400, 300);
    let id = view_id_for(&mut ipc, "drag-release");
    ipc.send(&format!(
        r#"{{"type":"view.layout","id":{id},"x":100,"y":100,"width":400,"height":300}}"#
    ));
    ipc.send(&format!(r#"{{"type":"view.focus","id":{id}}}"#));
    assert_eq!(ipc.expect("view.focused")["id"].as_u64(), Some(id));
    pump_for(&connection, &mut queue, &mut client, 150);

    // Park the pointer inside the window and press.
    ipc.send(r#"{"type":"input.pointer","x":200.0,"y":150.0}"#);
    let deadline = Instant::now() + Duration::from_secs(10);
    while !client.entered && Instant::now() < deadline {
        assert!(pump(&connection, &mut queue, &mut client), "client died");
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(
        client.entered,
        "the pointer never entered the window:\n{}",
        compositor.log()
    );

    ipc.send(r#"{"type":"input.button","button":272,"pressed":true}"#);
    let deadline = Instant::now() + Duration::from_secs(10);
    while !client.move_requested && Instant::now() < deadline {
        assert!(pump(&connection, &mut queue, &mut client), "client died");
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(
        client.move_requested,
        "the press never reached the client:\n{}",
        compositor.log()
    );
    // Let `xdg_toplevel.move` reach the compositor and install the grab, then
    // drag the pointer.
    pump_for(&connection, &mut queue, &mut client, 250);
    ipc.send(r#"{"type":"input.pointer","x":280.0,"y":200.0}"#);

    let mut saw_delta = false;
    let deadline = Instant::now() + Duration::from_secs(10);
    while !saw_delta && Instant::now() < deadline {
        for message in ipc.drain(Duration::from_millis(100)) {
            if message["type"] == "shell.command" && message["command"] == "layout.move.delta" {
                saw_delta = true;
            }
        }
        assert!(pump(&connection, &mut queue, &mut client), "client died");
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(
        saw_delta,
        "the interactive move never sent a layout delta:\n{}",
        compositor.log()
    );

    // The release is the regression: it used to deadlock the main thread
    // inside the pointer grab's `unset`.
    ipc.send(r#"{"type":"input.button","button":272,"pressed":false}"#);
    ipc.send(r#"{"type":"output.query"}"#);
    let seen = ipc.until("output.layout");
    assert!(
        seen.iter()
            .any(|m| { m["type"] == "shell.command" && m["command"] == "layout.drag.end" }),
        "the release never ended the drag or never answered:\n{}",
        compositor.log()
    );

    // Pointer focus is back on the window under the cursor (still at
    // 280, 200 inside it after the drag).
    let deadline = Instant::now() + Duration::from_secs(10);
    while !client.entered && Instant::now() < deadline {
        assert!(pump(&connection, &mut queue, &mut client), "client died");
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(
        client.entered,
        "pointer focus was not re-aimed after the drag:\n{}",
        compositor.log()
    );
}
