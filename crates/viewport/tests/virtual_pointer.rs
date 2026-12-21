// SPDX-License-Identifier: GPL-3.0-or-later
//
// zwlr_virtual_pointer_manager_v1 drives a real window on a real compositor.
//
// The headless compositor runs with no shell and no physical seat. A target
// client maps two toplevels; a second Wayland client binds the virtual-pointer
// manager, asserts the global and version it was offered, and moves, clicks
// and scrolls. What the target observes is the proof: the pointer enters the
// right surface at the right local coordinates, the press activates the window
// and moves the keyboard to it, the release arrives, and the wheel notch is
// read as a vertical axis event.

mod common;

use common::Compositor;
use std::os::fd::{AsRawFd, BorrowedFd, FromRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::time::{Duration, Instant};
use wayland_client::backend::{ObjectId, WaylandError};
use wayland_client::protocol::{
    wl_buffer, wl_compositor, wl_keyboard, wl_pointer, wl_registry, wl_seat, wl_shm, wl_shm_pool,
    wl_surface,
};
use wayland_client::{delegate_noop, Connection, Dispatch, EventQueue, Proxy, QueueHandle, WEnum};
use wayland_protocols::xdg::shell::client::{xdg_surface, xdg_toplevel, xdg_wm_base};
use wayland_protocols_wlr::virtual_pointer::v1::client::{
    zwlr_virtual_pointer_manager_v1::ZwlrVirtualPointerManagerV1,
    zwlr_virtual_pointer_v1::ZwlrVirtualPointerV1,
};

struct Paint {
    _buffer: wl_buffer::WlBuffer,
    _fd: OwnedFd,
    surface: wl_surface::WlSurface,
    _xdg: xdg_surface::XdgSurface,
    _toplevel: xdg_toplevel::XdgToplevel,
}

#[derive(Default)]
struct Target {
    compositor: Option<wl_compositor::WlCompositor>,
    shm: Option<wl_shm::WlShm>,
    wm_base: Option<xdg_wm_base::XdgWmBase>,
    pointer: Option<wl_pointer::WlPointer>,
    keyboard: Option<wl_keyboard::WlKeyboard>,
    windows: Vec<Paint>,
    configured: bool,
    closed: bool,
    pointer_surface: Option<ObjectId>,
    pointer_pos: Option<(f64, f64)>,
    buttons: Vec<(u32, bool)>,
    axes: Vec<(bool, f64)>,
    keyboard_surface: Option<ObjectId>,
}

impl Dispatch<wl_registry::WlRegistry, ()> for Target {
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
                state.keyboard = Some(seat.get_keyboard(qh, ()));
            }
            _ => {}
        }
    }
}

delegate_noop!(Target: ignore wl_compositor::WlCompositor);
delegate_noop!(Target: ignore wl_shm::WlShm);
delegate_noop!(Target: ignore wl_shm_pool::WlShmPool);
delegate_noop!(Target: ignore wl_surface::WlSurface);
delegate_noop!(Target: ignore wl_buffer::WlBuffer);
delegate_noop!(Target: ignore wl_seat::WlSeat);

impl Dispatch<wl_pointer::WlPointer, ()> for Target {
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
                surface,
                surface_x,
                surface_y,
                ..
            } => {
                state.pointer_surface = Some(surface.id());
                state.pointer_pos = Some((surface_x, surface_y));
            }
            wl_pointer::Event::Leave { surface, .. }
                if state.pointer_surface.as_ref() == Some(&surface.id()) =>
            {
                state.pointer_surface = None;
            }
            wl_pointer::Event::Motion {
                surface_x,
                surface_y,
                ..
            } => state.pointer_pos = Some((surface_x, surface_y)),
            wl_pointer::Event::Button {
                button,
                state: button_state,
                ..
            } => state.buttons.push((
                button,
                matches!(button_state, WEnum::Value(wl_pointer::ButtonState::Pressed)),
            )),
            wl_pointer::Event::Axis { axis, value, .. } => state.axes.push((
                matches!(axis, WEnum::Value(wl_pointer::Axis::VerticalScroll)),
                value,
            )),
            _ => {}
        }
    }
}

impl Dispatch<wl_keyboard::WlKeyboard, ()> for Target {
    fn event(
        state: &mut Self,
        _: &wl_keyboard::WlKeyboard,
        event: wl_keyboard::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_keyboard::Event::Enter { surface, .. } => {
                state.keyboard_surface = Some(surface.id());
            }
            wl_keyboard::Event::Leave { surface, .. }
                if state.keyboard_surface.as_ref() == Some(&surface.id()) =>
            {
                state.keyboard_surface = None;
            }
            _ => {}
        }
    }
}

impl Dispatch<xdg_wm_base::XdgWmBase, ()> for Target {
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

impl Dispatch<xdg_surface::XdgSurface, ()> for Target {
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

impl Dispatch<xdg_toplevel::XdgToplevel, ()> for Target {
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

/// A solid-colour shm buffer, written with pwrite so nothing has to be mapped.
fn paint(
    shm: &wl_shm::WlShm,
    w: i32,
    h: i32,
    color: u32,
    qh: &QueueHandle<Target>,
) -> (wl_buffer::WlBuffer, OwnedFd) {
    let name = b"viewport-virtual-pointer\0";
    let fd = unsafe { libc::memfd_create(name.as_ptr() as *const libc::c_char, 0) };
    assert!(fd >= 0, "memfd_create failed");
    let fd = unsafe { OwnedFd::from_raw_fd(fd) };
    let stride = w as usize * 4;
    let size = stride * h as usize;
    assert_eq!(
        unsafe { libc::ftruncate(fd.as_raw_fd(), size as libc::off_t) },
        0,
        "ftruncate failed"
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
    (buffer, fd)
}

/// Map one toplevel and wait for its initial configure.
fn make_window(app: &mut Target, queue: &mut EventQueue<Target>, app_id: &str, w: i32, h: i32) {
    let qh = queue.handle();
    let surface = app
        .compositor
        .as_ref()
        .expect("wl_compositor")
        .create_surface(&qh, ());
    let xdg = app
        .wm_base
        .as_ref()
        .expect("xdg_wm_base")
        .get_xdg_surface(&surface, &qh, ());
    let toplevel = xdg.get_toplevel(&qh, ());
    toplevel.set_app_id(app_id.to_owned());
    toplevel.set_title(app_id.to_owned());
    let (buffer, fd) = paint(app.shm.as_ref().expect("wl_shm"), w, h, 0xff3050a0, &qh);
    // The initial commit carries no buffer: the configure must be acked first.
    surface.commit();
    app.configured = false;
    let deadline = Instant::now() + Duration::from_secs(5);
    while !app.configured && Instant::now() < deadline {
        queue.roundtrip(app).expect("initial configure");
    }
    assert!(app.configured, "{app_id} was never configured");
    surface.attach(Some(&buffer), 0, 0);
    surface.commit();
    queue.roundtrip(app).expect("post-configure commit");
    app.windows.push(Paint {
        _buffer: buffer,
        _fd: fd,
        surface,
        _xdg: xdg,
        _toplevel: toplevel,
    });
}

/// Read whatever arrived without blocking, dispatch it, flush. False when the
/// connection is gone.
fn pump(connection: &Connection, queue: &mut EventQueue<Target>, app: &mut Target) -> bool {
    if let Some(guard) = connection.prepare_read() {
        if let Err(err) = guard.read() {
            let empty =
                matches!(&err, WaylandError::Io(e) if e.kind() == std::io::ErrorKind::WouldBlock);
            if !empty {
                return false;
            }
        }
    }
    queue.dispatch_pending(app).expect("dispatch");
    connection.flush().is_ok()
}

/// Pump until `done` holds or `within` passes.
fn wait_until(
    connection: &Connection,
    queue: &mut EventQueue<Target>,
    app: &mut Target,
    within: Duration,
    done: impl Fn(&Target) -> bool,
) -> bool {
    let deadline = Instant::now() + within;
    while Instant::now() < deadline {
        assert!(pump(connection, queue, app), "the window connection died");
        if done(app) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    done(app)
}

/// Wait for the `view.added` of one app_id, re-asking on each pass.
fn view_id_for(ipc: &mut common::Client, app_id: &str) -> u64 {
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        ipc.send(r#"{"type":"view.query"}"#);
        for message in ipc.drain(Duration::from_millis(200)) {
            if message["type"] == "view.added" && message["app_id"] == app_id {
                return message["id"].as_u64().expect("view id");
            }
        }
    }
    panic!("no view.added for {app_id}");
}

fn open_connection(compositor: &Compositor) -> Connection {
    let display = compositor
        .wayland_display()
        .expect("the compositor never announced a Wayland display");
    let runtime = std::env::var_os("XDG_RUNTIME_DIR").expect("XDG_RUNTIME_DIR");
    Connection::from_socket(
        UnixStream::connect(PathBuf::from(runtime).join(display)).expect("Wayland socket"),
    )
    .expect("Wayland connection")
}

#[derive(Default)]
struct Vptr {
    globals: Vec<String>,
    advertised_version: Option<u32>,
    seat: Option<wl_seat::WlSeat>,
    manager: Option<ZwlrVirtualPointerManagerV1>,
}

impl Dispatch<wl_registry::WlRegistry, ()> for Vptr {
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
        state.globals.push(interface.clone());
        match interface.as_str() {
            "wl_seat" => {
                let seat: wl_seat::WlSeat = registry.bind(name, version.min(5), qh, ());
                state.seat = Some(seat);
            }
            "zwlr_virtual_pointer_manager_v1" => {
                state.advertised_version = Some(version);
                let manager: ZwlrVirtualPointerManagerV1 =
                    registry.bind(name, version.min(2), qh, ());
                state.manager = Some(manager);
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_seat::WlSeat, ()> for Vptr {
    fn event(
        _: &mut Self,
        _: &wl_seat::WlSeat,
        _: wl_seat::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ZwlrVirtualPointerManagerV1, ()> for Vptr {
    fn event(
        _: &mut Self,
        _: &ZwlrVirtualPointerManagerV1,
        _: <ZwlrVirtualPointerManagerV1 as Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ZwlrVirtualPointerV1, ()> for Vptr {
    fn event(
        _: &mut Self,
        _: &ZwlrVirtualPointerV1,
        _: <ZwlrVirtualPointerV1 as Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

#[test]
fn virtual_pointer_moves_clicks_and_scrolls_a_real_window() {
    let compositor = Compositor::builder("virtual-pointer")
        .prefix("viewport-virtual-pointer")
        .no_shell()
        .start();

    // Target client: two windows, so the click below is shown to move focus
    // from one to the other rather than finding it already there.
    let connection = open_connection(&compositor);
    let mut queue = connection.new_event_queue();
    let qh = queue.handle();
    connection.display().get_registry(&qh, ());
    let mut target = Target::default();
    queue.roundtrip(&mut target).expect("target globals");
    assert!(
        target.pointer.is_some() && target.keyboard.is_some(),
        "the seat never offered both pointer and keyboard: {:?}",
        compositor.log()
    );

    let mut ipc = compositor.connect();
    make_window(&mut target, &mut queue, "vp-target-a", 400, 300);
    make_window(&mut target, &mut queue, "vp-target-b", 600, 400);
    let a = view_id_for(&mut ipc, "vp-target-a");
    let b = view_id_for(&mut ipc, "vp-target-b");
    let surface_a = target.windows[0].surface.id();
    let surface_b = target.windows[1].surface.id();
    ipc.send(&format!(
        r#"{{"type":"view.layout","id":{a},"x":0,"y":0,"width":400,"height":300}}"#
    ));
    ipc.send(&format!(
        r#"{{"type":"view.layout","id":{b},"x":800,"y":0,"width":600,"height":400}}"#
    ));
    // A view.query round-trip: the layout requests ahead of it have run.
    ipc.send(r#"{"type":"view.query"}"#);
    let _ = ipc.expect("config");
    // Focus A: the positive control for the click below.
    ipc.send(&format!(r#"{{"type":"view.focus","id":{a}}}"#));
    assert_eq!(
        ipc.expect("view.focused")["id"].as_u64(),
        Some(a),
        "window A did not take focus"
    );
    assert!(
        wait_until(
            &connection,
            &mut queue,
            &mut target,
            Duration::from_secs(5),
            |t| t.keyboard_surface.as_ref() == Some(&surface_a)
        ),
        "window A never received the keyboard:\n{}",
        compositor.log()
    );

    // Virtual pointer client: binds the manager and asserts what it was
    // offered before using it.
    let vp_connection = open_connection(&compositor);
    let mut vp_queue = vp_connection.new_event_queue();
    let vp_qh = vp_queue.handle();
    vp_connection.display().get_registry(&vp_qh, ());
    let mut vp = Vptr::default();
    vp_queue.roundtrip(&mut vp).expect("vptr globals");
    assert_eq!(
        vp.advertised_version,
        Some(2),
        "zwlr_virtual_pointer_manager_v1 was not advertised at version 2; globals: {:?}",
        vp.globals
    );
    println!("ok: compositor advertised zwlr_virtual_pointer_manager_v1 version 2");
    let manager = vp.manager.clone().expect("manager global");
    let seat = vp.seat.clone().expect("wl_seat global");
    let vptr = manager.create_virtual_pointer(Some(&seat), &vp_qh, ());
    vp_connection.flush().expect("flush vptr");
    vp_queue
        .roundtrip(&mut vp)
        .expect("virtual pointer created");

    // Motion: absolute over the whole 1920x1080 layout, into window B at
    // (800..1400, 0..400). (900, 100) lands at B's surface-local (100, 100).
    vptr.motion_absolute(1, 900, 100, 1920, 1080);
    vptr.frame();
    vp_connection.flush().expect("flush motion");
    vp_queue.roundtrip(&mut vp).expect("motion handled");
    assert!(
        wait_until(
            &connection,
            &mut queue,
            &mut target,
            Duration::from_secs(5),
            |t| t.pointer_surface.as_ref() == Some(&surface_b)
                && t.pointer_pos == Some((100.0, 100.0))
        ),
        "window B never observed the pointer enter at (100, 100): {:?} {:?}\n{}",
        target.pointer_surface,
        target.pointer_pos,
        compositor.log()
    );
    println!("ok: virtual pointer motion reached window B at surface-local (100, 100)");

    // Button press: the click activates B, moving the keyboard from A to B.
    vptr.button(2, 0x110, wl_pointer::ButtonState::Pressed);
    vptr.frame();
    vp_connection.flush().expect("flush press");
    vp_queue.roundtrip(&mut vp).expect("press handled");
    assert_eq!(
        ipc.expect("view.focused")["id"].as_u64(),
        Some(b),
        "the virtual pointer click did not activate window B"
    );
    assert!(
        wait_until(
            &connection,
            &mut queue,
            &mut target,
            Duration::from_secs(5),
            |t| t.keyboard_surface.as_ref() == Some(&surface_b)
                && t.buttons.contains(&(0x110, true))
        ),
        "window B never observed the click / keyboard focus: focus {:?}, buttons {:?}\n{}",
        target.keyboard_surface,
        target.buttons,
        compositor.log()
    );
    println!("ok: virtual pointer press activated window B and reached its wl_pointer");

    // Release: the client sees the matching button-up.
    vptr.button(3, 0x110, wl_pointer::ButtonState::Released);
    vptr.frame();
    vp_connection.flush().expect("flush release");
    vp_queue.roundtrip(&mut vp).expect("release handled");
    assert!(
        wait_until(
            &connection,
            &mut queue,
            &mut target,
            Duration::from_secs(5),
            |t| t.buttons.contains(&(0x110, false))
        ),
        "window B never observed the button release: {:?}\n{}",
        target.buttons,
        compositor.log()
    );
    println!("ok: virtual pointer release reached window B");

    // Scroll: one wheel notch down (positive vertical), with the discrete
    // step cua-driver sends. The target reads it as a vertical axis event.
    vptr.axis_source(wl_pointer::AxisSource::Wheel);
    vptr.axis_discrete(4, wl_pointer::Axis::VerticalScroll, 15.0, 1);
    vptr.frame();
    vp_connection.flush().expect("flush scroll");
    vp_queue.roundtrip(&mut vp).expect("scroll handled");
    assert!(
        wait_until(
            &connection,
            &mut queue,
            &mut target,
            Duration::from_secs(5),
            |t| t
                .axes
                .iter()
                .any(|(vertical, value)| *vertical && (*value - 15.0).abs() < 0.01)
        ),
        "window B never observed the vertical scroll: {:?}\n{}",
        target.axes,
        compositor.log()
    );
    println!("ok: virtual pointer wheel notch reached window B as a vertical axis event");
}
