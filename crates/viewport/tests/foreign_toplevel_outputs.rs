// SPDX-License-Identifier: GPL-3.0-or-later
//
// A window out of the Space keeps the outputs it last had.
//
// wlr-foreign-toplevel-management has no "not on screen" output state: a
// window that is minimized or living on a workspace the shell is not showing
// is still *on* the outputs it was on, and `minimized` is how the protocol
// says it is not visible. The output list is what a per-monitor taskbar sorts
// its windows by, so a window that is taken out of the Space must not be
// answered with an empty one.
//
// The defect this pins: `ViewportState::sync_foreign_outputs_for` only asked
// whether a view was mapped. A minimized or workspace-hidden window is mapped
// but is not in the `Space` — `view.minimized true` and `view.visible false`
// both unmap it — so `space.outputs_for_element` answered nothing, and the
// next output change (the full pass that runs when a monitor arrives) sent
// `output_leave` for every monitor the window had been on. Every per-monitor
// taskbar dropped it until the shell laid it out again.
//
// The harness is the headless compositor, one real Wayland client that maps a
// toplevel and binds the manager on the same connection, and the control
// socket to place the window, take it off the desk, and plug in monitors.
// Moving a *placed* window between two outputs is the positive control: the
// leave events this pins are missing must still be sent when the window
// really has left an output.

mod common;

use common::Compositor;
use std::os::fd::{AsRawFd, BorrowedFd, FromRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::time::{Duration, Instant};
use wayland_client::backend::ObjectId;
use wayland_client::backend::WaylandError;
use wayland_client::protocol::{
    wl_buffer, wl_compositor, wl_output, wl_registry, wl_shm, wl_shm_pool, wl_surface,
};
use wayland_client::{delegate_noop, Connection, Dispatch, EventQueue, Proxy, QueueHandle};
use wayland_protocols::xdg::shell::client::{xdg_surface, xdg_toplevel, xdg_wm_base};
use wayland_protocols_wlr::foreign_toplevel::v1::client::{
    zwlr_foreign_toplevel_handle_v1, zwlr_foreign_toplevel_handle_v1::ZwlrForeignToplevelHandleV1,
    zwlr_foreign_toplevel_manager_v1,
    zwlr_foreign_toplevel_manager_v1::ZwlrForeignToplevelManagerV1,
};

/// The buffer and the proxies of one mapped toplevel, kept alive together:
/// dropping the buffer or the surface with the window still up unmaps it.
struct Paint {
    _buffer: wl_buffer::WlBuffer,
    _fd: OwnedFd,
    _surface: wl_surface::WlSurface,
    _xdg: xdg_surface::XdgSurface,
    _toplevel: xdg_toplevel::XdgToplevel,
}

#[derive(Default)]
struct App {
    compositor: Option<wl_compositor::WlCompositor>,
    shm: Option<wl_shm::WlShm>,
    wm_base: Option<xdg_wm_base::XdgWmBase>,
    paint: Option<Paint>,
    manager: Option<ZwlrForeignToplevelManagerV1>,
    handle: Option<ZwlrForeignToplevelHandleV1>,
    /// The outputs the handle says the window is on, kept as the set a
    /// taskbar per monitor actually draws from: `output_enter` adds and
    /// `output_leave` removes. A window wrongly answered with an empty list
    /// goes empty here and nothing puts it back while the shell is not laying
    /// it out.
    on: Vec<ObjectId>,
    /// Every `output_leave` in order, so the one a real move sends can be
    /// named.
    leaves: Vec<ObjectId>,
    configured: bool,
    closed: bool,
}

impl Dispatch<wl_registry::WlRegistry, ()> for App {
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
            "wl_output" => {
                // Bound only so the global is not missing from the client's
                // world; every output the handle names arrives on the handle.
                let _: wl_output::WlOutput = registry.bind(name, version.min(4), qh, ());
            }
            "zwlr_foreign_toplevel_manager_v1" => {
                state.manager = Some(registry.bind(name, version.min(3), qh, ()))
            }
            _ => {}
        }
    }
}

delegate_noop!(App: ignore wl_compositor::WlCompositor);
delegate_noop!(App: ignore wl_shm::WlShm);
delegate_noop!(App: ignore wl_shm_pool::WlShmPool);
delegate_noop!(App: ignore wl_surface::WlSurface);
delegate_noop!(App: ignore wl_buffer::WlBuffer);
delegate_noop!(App: ignore wl_output::WlOutput);

impl Dispatch<xdg_wm_base::XdgWmBase, ()> for App {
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

impl Dispatch<xdg_surface::XdgSurface, ()> for App {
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

impl Dispatch<xdg_toplevel::XdgToplevel, ()> for App {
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

impl Dispatch<ZwlrForeignToplevelManagerV1, ()> for App {
    fn event(
        state: &mut Self,
        _: &ZwlrForeignToplevelManagerV1,
        event: zwlr_foreign_toplevel_manager_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let zwlr_foreign_toplevel_manager_v1::Event::Toplevel { toplevel } = event {
            state.handle = Some(toplevel);
        }
    }

    wayland_client::event_created_child!(App, ZwlrForeignToplevelManagerV1, [
        zwlr_foreign_toplevel_manager_v1::EVT_TOPLEVEL_OPCODE => (ZwlrForeignToplevelHandleV1, ()),
    ]);
}

impl Dispatch<ZwlrForeignToplevelHandleV1, ()> for App {
    fn event(
        state: &mut Self,
        _: &ZwlrForeignToplevelHandleV1,
        event: zwlr_foreign_toplevel_handle_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            zwlr_foreign_toplevel_handle_v1::Event::OutputEnter { output } => {
                let id = output.id();
                if !state.on.contains(&id) {
                    state.on.push(id);
                }
            }
            zwlr_foreign_toplevel_handle_v1::Event::OutputLeave { output } => {
                let id = output.id();
                state.on.retain(|other| other != &id);
                state.leaves.push(id);
            }
            zwlr_foreign_toplevel_handle_v1::Event::Closed => state.closed = true,
            _ => {}
        }
    }
}

/// A solid-colour shm buffer, written with pwrite so nothing has to be mapped.
fn paint(
    shm: &wl_shm::WlShm,
    w: i32,
    h: i32,
    color: u32,
    qh: &QueueHandle<App>,
) -> (wl_buffer::WlBuffer, OwnedFd) {
    let name = b"viewport-foreign-outputs\0";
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
fn make_window(app: &mut App, queue: &mut EventQueue<App>, app_id: &str) {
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
    let (buffer, fd) = paint(app.shm.as_ref().expect("wl_shm"), 320, 240, 0xff3050a0, &qh);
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
    app.paint = Some(Paint {
        _buffer: buffer,
        _fd: fd,
        _surface: surface,
        _xdg: xdg,
        _toplevel: toplevel,
    });
}

/// Read whatever arrived without blocking, dispatch it, flush. False when the
/// connection is gone.
fn pump(connection: &Connection, queue: &mut EventQueue<App>, app: &mut App) -> bool {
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

/// Pump the connection for `within`, so a late event has every chance to be
/// seen before a "nothing arrived" assertion speaks.
fn pump_for(connection: &Connection, queue: &mut EventQueue<App>, app: &mut App, within: Duration) {
    let deadline = Instant::now() + within;
    while Instant::now() < deadline {
        assert!(pump(connection, queue, app), "the window connection died");
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// The window connection, its event queue and the state they dispatch into,
/// borrowed together so the pacing helpers can take one handle rather than
/// three separate arguments.
struct Pump<'a> {
    connection: &'a Connection,
    queue: &'a mut EventQueue<App>,
    app: &'a mut App,
}

/// Ask for one rectangle, and keep asking, while pumping — the way the shell
/// re-sends a window's rectangle on every frame of an animation, and the only
/// way a move is noticed at all.
///
/// The compositor records which outputs an element is on when the `Space`
/// refreshes, so the first answer about a window that was just mapped is an
/// empty one; one `view.layout` is not enough to see the enter it earns. A
/// rectangle that changed nothing sends nothing, so resending is free on the
/// wire.
fn place_until(
    ipc: &mut common::Client,
    id: u64,
    rect: (i32, i32, i32, i32),
    pump_state: &mut Pump<'_>,
    within: Duration,
    done: impl Fn(&App) -> bool,
) -> bool {
    let deadline = Instant::now() + within;
    while Instant::now() < deadline {
        if done(pump_state.app) {
            return true;
        }
        place(ipc, id, rect.0, rect.1, rect.2, rect.3);
        pump_for(
            pump_state.connection,
            &mut *pump_state.queue,
            &mut *pump_state.app,
            Duration::from_millis(40),
        );
    }
    done(pump_state.app)
}

/// Wait for the `view.added` of one app_id, asking for a replay each time the
/// drain comes up empty — the map can land before or after this is called.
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

/// The rectangle of the named output, from the compositor's own answer.
///
/// Anything the compositor pushed before the question is thrown away first:
/// the reply wanted is the arrangement that has the output just plugged in.
fn output_rect(ipc: &mut common::Client, name: &str) -> (i32, i32, i32, i32) {
    let _ = ipc.drain(Duration::from_millis(100));
    ipc.send(r#"{"type":"output.query"}"#);
    for layout in ipc.until("output.layout") {
        if layout["type"] != "output.layout" {
            continue;
        }
        let Some(outputs) = layout["outputs"].as_array() else {
            continue;
        };
        for output in outputs {
            if output["name"] == name {
                return (
                    output["x"].as_i64().expect("x") as i32,
                    output["y"].as_i64().expect("y") as i32,
                    output["width"].as_i64().expect("width") as i32,
                    output["height"].as_i64().expect("height") as i32,
                );
            }
        }
    }
    panic!("no output layout naming {name}");
}

fn place(ipc: &mut common::Client, id: u64, x: i32, y: i32, w: i32, h: i32) {
    ipc.send(&format!(
        r#"{{"type":"view.layout","id":{id},"x":{x},"y":{y},"width":{w},"height":{h}}}"#
    ));
}

#[test]
fn a_window_out_of_the_space_keeps_the_outputs_it_had() {
    let compositor = Compositor::builder("foreign-outputs")
        .prefix("viewport-foreign-outputs")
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
    let mut app = App::default();
    queue.roundtrip(&mut app).expect("globals");
    assert!(
        app.manager.is_some(),
        "the compositor serves no zwlr_foreign_toplevel_manager_v1"
    );

    let mut ipc = compositor.connect();
    make_window(&mut app, &mut queue, "foreign-outputs");
    let id = view_id_for(&mut ipc, "foreign-outputs");

    // The window the manager was told about, and the output it starts on.
    assert!(
        place_until(
            &mut ipc,
            id,
            (0, 0, 800, 600),
            &mut Pump {
                connection: &connection,
                queue: &mut queue,
                app: &mut app,
            },
            Duration::from_secs(8),
            |app| app.handle.is_some() && app.on.len() == 1
        ),
        "the placed window was never put on an output: {:?} -> {:?}\n{}",
        app.on,
        app.leaves,
        compositor.log()
    );
    assert!(
        app.leaves.is_empty(),
        "a freshly placed window was sent output_leave"
    );
    let first = app.on[0].clone();

    // A second monitor. A window that stayed on the first one is on the same
    // output as before, so the full pass has nothing to say about it.
    ipc.send(r#"{"type":"output.test_add"}"#);
    output_rect(&mut ipc, "HEADLESS-2");
    pump_for(
        &connection,
        &mut queue,
        &mut app,
        Duration::from_millis(400),
    );
    assert_eq!(
        app.on,
        vec![first.clone()],
        "the full pass after a monitor arrived moved a window that did not move: {:?} -> {:?}",
        app.on,
        app.leaves
    );
    assert!(
        app.leaves.is_empty(),
        "a window that did not move was sent output_leave"
    );

    // The positive control: a window that really crosses onto the second
    // output is still sent the leave. Without this, "never send output_leave"
    // would pass every assertion above.
    let (x2, y2, _, _) = output_rect(&mut ipc, "HEADLESS-2");
    assert!(
        place_until(
            &mut ipc,
            id,
            (x2, y2, 800, 600),
            &mut Pump {
                connection: &connection,
                queue: &mut queue,
                app: &mut app,
            },
            Duration::from_secs(8),
            |app| app.leaves.len() == 1 && app.on.len() == 1 && app.on[0] != first
        ),
        "a placed window moving onto another output sent no leave/enter: {:?} -> {:?}\n{}",
        app.on,
        app.leaves,
        compositor.log()
    );
    assert_eq!(
        app.leaves[0], first,
        "the leave named an output the window was never entered on"
    );
    let second = app.on[0].clone();

    // And back, so the window is on the first output again.
    assert!(
        place_until(
            &mut ipc,
            id,
            (0, 0, 800, 600),
            &mut Pump {
                connection: &connection,
                queue: &mut queue,
                app: &mut app,
            },
            Duration::from_secs(8),
            |app| app.leaves.len() == 2 && app.on == vec![first.clone()]
        ),
        "the window did not come back to the first output: {:?} -> {:?}\n{}",
        app.on,
        app.leaves,
        compositor.log()
    );
    assert_eq!(app.leaves[1], second);

    // Off the desk: the shell hides the window and it leaves the Space. It is
    // still mapped, and still on HEADLESS-1.
    ipc.send(&format!(
        r#"{{"type":"view.visible","id":{id},"visible":false}}"#
    ));

    // The third monitor. This is the full pass that used to empty the list, and
    // no layout follows it — the shell is not drawing a window it has hidden —
    // so an emptied list here is one the taskbars never get back.
    ipc.send(r#"{"type":"output.test_add"}"#);
    output_rect(&mut ipc, "HEADLESS-3");
    pump_for(
        &connection,
        &mut queue,
        &mut app,
        Duration::from_millis(600),
    );
    assert_eq!(
        app.on,
        vec![first.clone()],
        "a hidden window was dropped from the outputs it was on by the next output change: \
         {:?} -> {:?}\n{}",
        app.on,
        app.leaves,
        compositor.log()
    );

    // The same for a minimized window: the other way out of the Space, and
    // equally mapped.
    ipc.send(&format!(
        r#"{{"type":"view.minimized","id":{id},"minimized":true}}"#
    ));
    ipc.send(r#"{"type":"output.test_add"}"#);
    output_rect(&mut ipc, "HEADLESS-4");
    pump_for(
        &connection,
        &mut queue,
        &mut app,
        Duration::from_millis(600),
    );
    assert_eq!(
        app.on,
        vec![first.clone()],
        "a minimized window was dropped from the outputs it was on by the next output change: \
         {:?} -> {:?}\n{}",
        app.on,
        app.leaves,
        compositor.log()
    );

    // Shown again: un-minimized, and then laid out, which is what puts it back
    // in the Space and un-hides it. The list it kept was the right one, so it
    // is on HEADLESS-1 again the moment it is drawn — a taskbar that kept it
    // never saw it leave.
    ipc.send(&format!(
        r#"{{"type":"view.minimized","id":{id},"minimized":false}}"#
    ));
    assert!(
        place_until(
            &mut ipc,
            id,
            (0, 0, 800, 600),
            &mut Pump {
                connection: &connection,
                queue: &mut queue,
                app: &mut app,
            },
            Duration::from_secs(8),
            |app| app.on == vec![first.clone()]
        ),
        "a window laid out again did not come back to the output it kept: {:?} -> {:?}\n{}",
        app.on,
        app.leaves,
        compositor.log()
    );

    println!("ok: a window out of the Space keeps the outputs it had");
}
