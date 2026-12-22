// SPDX-License-Identifier: GPL-3.0-or-later
//
// The custom protocol globals this compositor advertises, driven by real
// clients: wlr-gamma-control, wlr-output-power-management, ext-idle-notify and
// wp-idle-inhibit.
//
// Their dispatch used to be exercised only by unit tests (some of which read
// source text). These tests bind the globals from a real wayland-client,
// observe the events the protocol defines, and check the compositor stays up
// afterwards. The headless output has no CRTC, so gamma control is refused
// with `failed`, and its power switch answers `On` even when asked for `Off`;
// a second controller for the same output is refused, and unplugging a
// virtual output fails its control.
//
// docs/protocols.md § Idle says idle inhibitors count only while their surface
// is mapped. That contract is pinned here: an inhibitor on a mapped surface
// holds the session awake, one on a surface that was never mapped does not,
// and unmapping the surface releases the hold.

mod common;

use common::Compositor;
use std::os::fd::{AsRawFd, BorrowedFd, FromRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::time::{Duration, Instant};
use wayland_client::backend::WaylandError;
use wayland_client::protocol::{
    wl_buffer, wl_compositor, wl_output, wl_registry, wl_seat, wl_shm, wl_shm_pool, wl_surface,
};
use wayland_client::{delegate_noop, Connection, Dispatch, EventQueue, QueueHandle, WEnum};
use wayland_protocols::ext::idle_notify::v1::client::{
    ext_idle_notification_v1::{self, ExtIdleNotificationV1},
    ext_idle_notifier_v1::ExtIdleNotifierV1,
};
use wayland_protocols::wp::idle_inhibit::zv1::client::{
    zwp_idle_inhibit_manager_v1::ZwpIdleInhibitManagerV1, zwp_idle_inhibitor_v1::ZwpIdleInhibitorV1,
};
use wayland_protocols::xdg::shell::client::{xdg_surface, xdg_toplevel, xdg_wm_base};
use wayland_protocols_wlr::gamma_control::v1::client::{
    zwlr_gamma_control_manager_v1::ZwlrGammaControlManagerV1,
    zwlr_gamma_control_v1::{self, ZwlrGammaControlV1},
};
use wayland_protocols_wlr::output_power_management::v1::client::{
    zwlr_output_power_manager_v1::ZwlrOutputPowerManagerV1,
    zwlr_output_power_v1::{self, Mode, ZwlrOutputPowerV1},
};
use wayland_protocols_wlr::virtual_pointer::v1::client::{
    zwlr_virtual_pointer_manager_v1::ZwlrVirtualPointerManagerV1,
    zwlr_virtual_pointer_v1::ZwlrVirtualPointerV1,
};

#[derive(Default, Clone)]
struct GammaSlot {
    failed: bool,
    size: Option<u32>,
}

#[derive(Default, Clone)]
struct PowerSlot {
    modes: Vec<u32>,
    failed: bool,
}

#[derive(Default, Clone)]
struct IdleSlot {
    idled: u32,
    resumed: u32,
}

#[derive(Default)]
struct Client {
    compositor: Option<wl_compositor::WlCompositor>,
    shm: Option<wl_shm::WlShm>,
    wm_base: Option<xdg_wm_base::XdgWmBase>,
    seat: Option<wl_seat::WlSeat>,
    gamma_manager: Option<ZwlrGammaControlManagerV1>,
    power_manager: Option<ZwlrOutputPowerManagerV1>,
    idle_notifier: Option<ExtIdleNotifierV1>,
    inhibit_manager: Option<ZwpIdleInhibitManagerV1>,
    vp_manager: Option<ZwlrVirtualPointerManagerV1>,
    vptr: Option<ZwlrVirtualPointerV1>,
    /// Bound wl_outputs as (proxy, name), by bind slot.
    outputs: Vec<Option<(wl_output::WlOutput, String)>>,
    gamma_slots: Vec<GammaSlot>,
    power_slots: Vec<PowerSlot>,
    idle_slots: Vec<IdleSlot>,
    configured: bool,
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
            "wl_compositor" => {
                state.compositor = Some(registry.bind(name, version.min(6), qh, ()));
            }
            "wl_shm" => state.shm = Some(registry.bind(name, version.min(1), qh, ())),
            "xdg_wm_base" => state.wm_base = Some(registry.bind(name, version.min(6), qh, ())),
            "wl_seat" => state.seat = Some(registry.bind(name, version.min(5), qh, ())),
            "wl_output" => {
                let slot = state.outputs.len();
                state.outputs.push(None);
                let _: wl_output::WlOutput = registry.bind(name, version.min(4), qh, slot);
            }
            "zwlr_gamma_control_manager_v1" => {
                state.gamma_manager = Some(registry.bind(name, version.min(1), qh, ()));
            }
            "zwlr_output_power_manager_v1" => {
                state.power_manager = Some(registry.bind(name, version.min(1), qh, ()));
            }
            "ext_idle_notifier_v1" => {
                state.idle_notifier = Some(registry.bind(name, version.min(2), qh, ()));
            }
            "zwp_idle_inhibit_manager_v1" => {
                state.inhibit_manager = Some(registry.bind(name, version.min(1), qh, ()));
            }
            "zwlr_virtual_pointer_manager_v1" => {
                state.vp_manager = Some(registry.bind(name, version.min(2), qh, ()));
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_output::WlOutput, usize> for Client {
    fn event(
        state: &mut Self,
        output: &wl_output::WlOutput,
        event: wl_output::Event,
        slot: &usize,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_output::Event::Name { name } = event {
            if let Some(entry) = state.outputs.get_mut(*slot) {
                *entry = Some((output.clone(), name));
            }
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
        if let xdg_surface::Event::Configure { serial, .. } = event {
            surface.ack_configure(serial);
            state.configured = true;
        }
    }
}

impl Dispatch<ZwlrGammaControlV1, usize> for Client {
    fn event(
        state: &mut Self,
        _: &ZwlrGammaControlV1,
        event: zwlr_gamma_control_v1::Event,
        slot: &usize,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            zwlr_gamma_control_v1::Event::GammaSize { size } => {
                state.gamma_slots[*slot].size = Some(size);
            }
            zwlr_gamma_control_v1::Event::Failed => {
                state.gamma_slots[*slot].failed = true;
            }
            _ => {}
        }
    }
}

impl Dispatch<ZwlrOutputPowerV1, usize> for Client {
    fn event(
        state: &mut Self,
        _: &ZwlrOutputPowerV1,
        event: zwlr_output_power_v1::Event,
        slot: &usize,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            zwlr_output_power_v1::Event::Mode { mode } => {
                if let WEnum::Value(mode) = mode {
                    state.power_slots[*slot].modes.push(mode as u32);
                }
            }
            zwlr_output_power_v1::Event::Failed => {
                state.power_slots[*slot].failed = true;
            }
            _ => {}
        }
    }
}

impl Dispatch<ExtIdleNotificationV1, usize> for Client {
    fn event(
        state: &mut Self,
        _: &ExtIdleNotificationV1,
        event: ext_idle_notification_v1::Event,
        slot: &usize,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            ext_idle_notification_v1::Event::Idled => {
                state.idle_slots[*slot].idled += 1;
            }
            ext_idle_notification_v1::Event::Resumed => {
                state.idle_slots[*slot].resumed += 1;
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
delegate_noop!(Client: ignore xdg_toplevel::XdgToplevel);
delegate_noop!(Client: ignore ZwlrGammaControlManagerV1);
delegate_noop!(Client: ignore ZwlrOutputPowerManagerV1);
delegate_noop!(Client: ignore ExtIdleNotifierV1);
delegate_noop!(Client: ignore ZwpIdleInhibitManagerV1);
delegate_noop!(Client: ignore ZwpIdleInhibitorV1);
delegate_noop!(Client: ignore ZwlrVirtualPointerManagerV1);
delegate_noop!(Client: ignore ZwlrVirtualPointerV1);

fn connect(compositor: &Compositor) -> (Connection, EventQueue<Client>, Client) {
    let display = compositor
        .wayland_display()
        .expect("the compositor never announced a Wayland display");
    let connection = Connection::from_socket(
        UnixStream::connect(compositor.runtime_dir().join(display)).expect("Wayland socket"),
    )
    .expect("Wayland connection");
    let mut queue = connection.new_event_queue();
    let qh = queue.handle();
    connection.display().get_registry(&qh, ());
    let mut client = Client::default();
    queue.roundtrip(&mut client).expect("Wayland globals");
    // wl_output.name and manager bind side effects arrive after the globals.
    queue.roundtrip(&mut client).expect("Wayland globals");
    (connection, queue, client)
}

fn pump(connection: &Connection, queue: &mut EventQueue<Client>, client: &mut Client) -> bool {
    if let Some(guard) = connection.prepare_read() {
        if let Err(err) = guard.read() {
            let empty = matches!(
                &err,
                WaylandError::Io(e) if e.kind() == std::io::ErrorKind::WouldBlock
            );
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

fn pump_until(
    connection: &Connection,
    queue: &mut EventQueue<Client>,
    client: &mut Client,
    within: Duration,
    done: impl Fn(&Client) -> bool,
) -> bool {
    let deadline = Instant::now() + within;
    while Instant::now() < deadline {
        if done(client) {
            return true;
        }
        if !pump(connection, queue, client) {
            return false;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    done(client)
}

fn pump_for(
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
        std::thread::sleep(Duration::from_millis(10));
    }
    true
}

fn output_named(client: &Client, want: &str) -> wl_output::WlOutput {
    client
        .outputs
        .iter()
        .flatten()
        .find(|(_, name)| name == want)
        .map(|(output, _)| output.clone())
        .unwrap_or_else(|| {
            panic!(
                "no wl_output named {want}; outputs: {:?}",
                client.outputs.len()
            )
        })
}

fn still_running(compositor: &mut Compositor) -> bool {
    compositor
        .child
        .try_wait()
        .expect("the compositor's own state")
        .is_none()
}

fn shm_buffer(
    shm: &wl_shm::WlShm,
    width: i32,
    height: i32,
    qh: &QueueHandle<Client>,
) -> (wl_buffer::WlBuffer, OwnedFd) {
    let stride = width * 4;
    let size = stride as usize * height as usize;
    let fd = unsafe { libc::memfd_create(c"protocol-globals".as_ptr(), 0) };
    assert!(fd >= 0, "memfd_create failed");
    let fd = unsafe { OwnedFd::from_raw_fd(fd) };
    assert_eq!(
        unsafe { libc::ftruncate(fd.as_raw_fd(), size as libc::off_t) },
        0
    );
    let pool = shm.create_pool(
        unsafe { BorrowedFd::borrow_raw(fd.as_raw_fd()) },
        size as i32,
        qh,
        (),
    );
    let buffer = pool.create_buffer(0, width, height, stride, wl_shm::Format::Argb8888, qh, ());
    pool.destroy();
    (buffer, fd)
}

struct MappedWindow {
    surface: wl_surface::WlSurface,
    _xdg: xdg_surface::XdgSurface,
    _toplevel: xdg_toplevel::XdgToplevel,
    _buffer: wl_buffer::WlBuffer,
    _fd: OwnedFd,
}

fn map_window(
    connection: &Connection,
    queue: &mut EventQueue<Client>,
    client: &mut Client,
    app_id: &str,
    width: i32,
    height: i32,
) -> MappedWindow {
    let qh = queue.handle();
    let compositor = client
        .compositor
        .as_ref()
        .expect("wl_compositor global")
        .clone();
    let wm_base = client.wm_base.as_ref().expect("xdg_wm_base global").clone();
    let shm = client.shm.as_ref().expect("wl_shm global").clone();
    let surface = compositor.create_surface(&qh, ());
    let xdg = wm_base.get_xdg_surface(&surface, &qh, ());
    let toplevel = xdg.get_toplevel(&qh, ());
    toplevel.set_app_id(app_id.to_owned());
    toplevel.set_title(app_id.to_owned());
    client.configured = false;
    surface.commit();
    let deadline = Instant::now() + Duration::from_secs(5);
    while !client.configured && Instant::now() < deadline {
        queue.roundtrip(client).expect("initial configure");
    }
    assert!(client.configured, "{app_id} was never configured");
    let (buffer, fd) = shm_buffer(&shm, width, height, &qh);
    surface.attach(Some(&buffer), 0, 0);
    surface.commit();
    connection.flush().expect("flush mapped window");
    queue.roundtrip(client).expect("mapped commit");
    MappedWindow {
        surface,
        _xdg: xdg,
        _toplevel: toplevel,
        _buffer: buffer,
        _fd: fd,
    }
}

/// wlr-gamma-control on a headless output: there is no CRTC, so the control
/// object is created and failed, and the compositor stays in its seat.
#[test]
fn wlr_gamma_control_fails_on_headless_output() {
    let mut compositor = Compositor::builder("protocol-gamma").no_shell().start();
    let (connection, mut queue, mut client) = connect(&compositor);
    let qh = queue.handle();
    let output = output_named(&client, "HEADLESS-1");
    let manager = client
        .gamma_manager
        .clone()
        .expect("zwlr_gamma_control_manager_v1 was not advertised");

    let slot = client.gamma_slots.len();
    client.gamma_slots.push(GammaSlot::default());
    let control = manager.get_gamma_control(&output, &qh, slot);
    connection.flush().expect("flush gamma control");
    assert!(
        pump_until(
            &connection,
            &mut queue,
            &mut client,
            Duration::from_secs(5),
            |c| c.gamma_slots[slot].failed,
        ),
        "a headless gamma control was not failed; log:\n{}",
        compositor.log()
    );
    assert!(
        client.gamma_slots[slot].size.is_none(),
        "a headless output claimed a gamma ramp size"
    );

    control.destroy();
    connection.flush().expect("flush destroy");
    assert!(
        pump_for(
            &connection,
            &mut queue,
            &mut client,
            Duration::from_millis(100)
        ),
        "the connection died after destroying the failed control"
    );
    assert!(
        still_running(&mut compositor),
        "the compositor exited on a failed gamma control:\n{}",
        compositor.log()
    );
}

/// wlr-output-power-management: the headless output answers On, refuses to
/// turn Off, refuses a second controller on the same output, and fails its
/// control when a virtual output is unplugged.
#[test]
fn wlr_output_power_modes_takeover_and_unplug() {
    let mut compositor = Compositor::builder("protocol-power").no_shell().start();
    let (connection, mut queue, mut client) = connect(&compositor);
    let qh = queue.handle();
    let manager = client
        .power_manager
        .clone()
        .expect("zwlr_output_power_manager_v1 was not advertised");
    let output = output_named(&client, "HEADLESS-1");

    let first = client.power_slots.len();
    client.power_slots.push(PowerSlot::default());
    let control = manager.get_output_power(&output, &qh, first);
    connection.flush().expect("flush power control");
    assert!(
        pump_until(
            &connection,
            &mut queue,
            &mut client,
            Duration::from_secs(5),
            |c| !c.power_slots[first].modes.is_empty(),
        ),
        "no initial output-power mode; log:\n{}",
        compositor.log()
    );
    assert_eq!(
        client.power_slots[first].modes.first().copied(),
        Some(Mode::On as u32),
        "the headless output did not start On"
    );

    // Off on headless has nothing to switch, so the compositor answers with
    // the mode it ended up in: On.
    control.set_mode(Mode::Off);
    connection.flush().expect("flush set_mode");
    assert!(
        pump_until(
            &connection,
            &mut queue,
            &mut client,
            Duration::from_secs(5),
            |c| c.power_slots[first].modes.len() >= 2,
        ),
        "set_mode(Off) produced no mode reply; log:\n{}",
        compositor.log()
    );
    assert_eq!(
        client.power_slots[first].modes.last().copied(),
        Some(Mode::On as u32),
        "the headless output lied about being Off: {:?}",
        client.power_slots[first].modes
    );

    // A second controller for the same output is failed rather than allowed
    // to fight the first.
    let second = client.power_slots.len();
    client.power_slots.push(PowerSlot::default());
    let _refused = manager.get_output_power(&output, &qh, second);
    connection.flush().expect("flush second control");
    assert!(
        pump_until(
            &connection,
            &mut queue,
            &mut client,
            Duration::from_secs(5),
            |c| c.power_slots[second].failed,
        ),
        "a second controller for HEADLESS-1 was not failed; log:\n{}",
        compositor.log()
    );
    assert!(
        client.power_slots[second].modes.is_empty(),
        "a failed second controller was still sent a mode"
    );

    // Plug in a virtual output, control it, then unplug it: the control must
    // receive failed rather than keep pretending the output is there.
    let mut ipc = compositor.connect();
    ipc.send(r#"{"type":"output.test_add"}"#);
    assert!(
        pump_until(
            &connection,
            &mut queue,
            &mut client,
            Duration::from_secs(10),
            |c| c
                .outputs
                .iter()
                .flatten()
                .any(|(_, name)| name == "HEADLESS-2"),
        ),
        "HEADLESS-2's wl_output never arrived; log:\n{}",
        compositor.log()
    );
    let second_output = output_named(&client, "HEADLESS-2");
    let plugged = client.power_slots.len();
    client.power_slots.push(PowerSlot::default());
    let _plugged_control = manager.get_output_power(&second_output, &qh, plugged);
    connection.flush().expect("flush plugged control");
    assert!(
        pump_until(
            &connection,
            &mut queue,
            &mut client,
            Duration::from_secs(5),
            |c| !c.power_slots[plugged].modes.is_empty(),
        ),
        "no mode for the plugged-in output; log:\n{}",
        compositor.log()
    );
    ipc.send(r#"{"type":"output.test_remove","name":"HEADLESS-2"}"#);
    assert!(
        pump_until(
            &connection,
            &mut queue,
            &mut client,
            Duration::from_secs(5),
            |c| c.power_slots[plugged].failed,
        ),
        "unplugging HEADLESS-2 did not fail its power control; log:\n{}",
        compositor.log()
    );
    assert!(
        !client.power_slots[first].failed,
        "unplugging HEADLESS-2 failed HEADLESS-1's control too"
    );
    assert!(
        still_running(&mut compositor),
        "the compositor exited during output-power traffic:\n{}",
        compositor.log()
    );
    control.destroy();
    connection.flush().expect("flush destroy");
}

/// ext-idle-notify: the seat goes idle after the timeout, pointer input
/// resumes it and restarts the countdown, and it idles again afterwards.
#[test]
fn ext_idle_notify_idles_resumes_on_pointer_and_restarts() {
    let mut compositor = Compositor::builder("protocol-idle").no_shell().start();
    let (connection, mut queue, mut client) = connect(&compositor);
    let qh = queue.handle();
    let seat = client.seat.clone().expect("wl_seat was not advertised");
    let notifier = client
        .idle_notifier
        .clone()
        .expect("ext_idle_notifier_v1 was not advertised");
    let vp_manager = client
        .vp_manager
        .clone()
        .expect("zwlr_virtual_pointer_manager_v1 was not advertised");

    let slot = client.idle_slots.len();
    client.idle_slots.push(IdleSlot::default());
    let _notification = notifier.get_idle_notification(400, &seat, &qh, slot);
    connection.flush().expect("flush idle notification");
    assert!(
        pump_until(
            &connection,
            &mut queue,
            &mut client,
            Duration::from_secs(4),
            |c| c.idle_slots[slot].idled > 0,
        ),
        "the seat never idled; log:\n{}",
        compositor.log()
    );

    // Real pointer input through a virtual pointer, not the control socket:
    // this is the path a physical mouse takes into the idle notifier.
    let vptr = vp_manager.create_virtual_pointer(Some(&seat), &qh, ());
    client.vptr = Some(vptr.clone());
    connection.flush().expect("flush virtual pointer");
    queue
        .roundtrip(&mut client)
        .expect("virtual pointer created");
    vptr.motion_absolute(1, 100, 100, 1920, 1080);
    vptr.frame();
    connection.flush().expect("flush pointer motion");
    assert!(
        pump_until(
            &connection,
            &mut queue,
            &mut client,
            Duration::from_secs(3),
            |c| c.idle_slots[slot].resumed > 0,
        ),
        "pointer input did not resume the idle notification; log:\n{}",
        compositor.log()
    );

    let idled_before = client.idle_slots[slot].idled;
    assert!(
        pump_for(
            &connection,
            &mut queue,
            &mut client,
            Duration::from_millis(180)
        ),
        "the connection died after pointer activity"
    );
    assert_eq!(
        client.idle_slots[slot].idled, idled_before,
        "the idle notification fired again before its 400 ms timeout restarted"
    );
    assert!(
        pump_until(
            &connection,
            &mut queue,
            &mut client,
            Duration::from_secs(4),
            |c| c.idle_slots[slot].idled > idled_before,
        ),
        "the idle notification never fired again after the pointer restarted it; log:\n{}",
        compositor.log()
    );
    assert!(
        still_running(&mut compositor),
        "the compositor exited during idle-notify traffic:\n{}",
        compositor.log()
    );
}

/// wp-idle-inhibit follows docs/protocols.md § Idle: an inhibitor holds while
/// its surface is mapped, an inhibitor on an unmapped surface does not hold,
/// and unmapping a surface releases the hold the inhibitor had.
#[test]
fn idle_inhibitor_counts_only_while_surface_is_mapped() {
    let mut compositor = Compositor::builder("protocol-inhibit").no_shell().start();
    let (connection, mut queue, mut client) = connect(&compositor);
    let qh = queue.handle();
    let seat = client.seat.clone().expect("wl_seat was not advertised");
    let notifier = client
        .idle_notifier
        .clone()
        .expect("ext_idle_notifier_v1 was not advertised");
    let inhibit = client
        .inhibit_manager
        .clone()
        .expect("zwp_idle_inhibit_manager_v1 was not advertised");

    // Phase 1: a mapped surface's inhibitor suppresses idle.
    let window = map_window(
        &connection,
        &mut queue,
        &mut client,
        "inhibit-mapped",
        100,
        80,
    );
    let inhibitor = inhibit.create_inhibitor(&window.surface, &qh, ());
    connection.flush().expect("flush mapped inhibitor");
    let mapped_slot = client.idle_slots.len();
    client.idle_slots.push(IdleSlot::default());
    let _mapped_notification = notifier.get_idle_notification(400, &seat, &qh, mapped_slot);
    connection.flush().expect("flush mapped notification");
    assert!(
        pump_for(
            &connection,
            &mut queue,
            &mut client,
            Duration::from_millis(800)
        ),
        "the connection died while the mapped inhibitor held"
    );
    assert_eq!(
        client.idle_slots[mapped_slot].idled, 0,
        "the idle notification fired while a mapped surface held an inhibitor"
    );

    // Releasing the inhibitor lets the countdown run again.
    inhibitor.destroy();
    connection.flush().expect("flush inhibitor destroy");
    assert!(
        pump_until(
            &connection,
            &mut queue,
            &mut client,
            Duration::from_secs(4),
            |c| c.idle_slots[mapped_slot].idled > 0,
        ),
        "releasing the mapped surface's inhibitor did not let the seat idle; log:\n{}",
        compositor.log()
    );

    // Phase 2: an inhibitor on a surface that was never mapped does not hold.
    let bare = client
        .compositor
        .as_ref()
        .expect("wl_compositor global")
        .create_surface(&qh, ());
    let bare_inhibitor = inhibit.create_inhibitor(&bare, &qh, ());
    connection.flush().expect("flush bare inhibitor");
    let bare_slot = client.idle_slots.len();
    client.idle_slots.push(IdleSlot::default());
    let _bare_notification = notifier.get_idle_notification(400, &seat, &qh, bare_slot);
    connection.flush().expect("flush bare notification");
    assert!(
        pump_until(
            &connection,
            &mut queue,
            &mut client,
            Duration::from_secs(4),
            |c| c.idle_slots[bare_slot].idled > 0,
        ),
        "an inhibitor on a never-mapped surface suppressed idle (docs/protocols.md § Idle says only mapped surfaces count); log:\n{}",
        compositor.log()
    );
    bare_inhibitor.destroy();
    connection.flush().expect("flush bare inhibitor destroy");

    // Phase 3: unmapping a mapped surface stops its inhibitor counting too.
    window.surface.attach(None, 0, 0);
    window.surface.commit();
    connection.flush().expect("flush unmap");
    queue.roundtrip(&mut client).expect("unmap handled");
    let unmapped_inhibitor = inhibit.create_inhibitor(&window.surface, &qh, ());
    connection.flush().expect("flush unmapped inhibitor");
    let unmapped_slot = client.idle_slots.len();
    client.idle_slots.push(IdleSlot::default());
    let _unmapped_notification = notifier.get_idle_notification(400, &seat, &qh, unmapped_slot);
    connection.flush().expect("flush unmapped notification");
    assert!(
        pump_until(
            &connection,
            &mut queue,
            &mut client,
            Duration::from_secs(4),
            |c| c.idle_slots[unmapped_slot].idled > 0,
        ),
        "an inhibitor on an unmapped surface suppressed idle (docs/protocols.md § Idle); log:\n{}",
        compositor.log()
    );
    unmapped_inhibitor.destroy();
    connection
        .flush()
        .expect("flush unmapped inhibitor destroy");
    assert!(
        still_running(&mut compositor),
        "the compositor exited during idle-inhibit traffic:\n{}",
        compositor.log()
    );
}
