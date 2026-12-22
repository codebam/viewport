// SPDX-License-Identifier: GPL-3.0-or-later
//
// A deep, wide subsurface tree and large wl_region lists must not wedge or
// kill the headless compositor.
//
// The surface-tree walk, the client-region copy on commit, the opaque-region
// conversion during render state updates and the input-region hit test are all
// client-sized: a buggy or merely enthusiastic toolkit can attach a hundred
// subsurfaces and thousands of region rectangles to one toplevel. Nothing
// refuses that on the wire, so the only safe answer is to stay alive and keep
// serving ordinary requests.
//
// This is a liveness guard, not a benchmark: no timing or CPU assertions. One
// mapped toplevel carries 128 subsurfaces (a 64-deep chain and a 64-wide star),
// an input region and an opaque region of 2048 rectangles each; the test then
// checks the compositor is still running, `view.query` still answers with the
// window, one pointer move over the root region is survived, and a screencopy
// frame still completes within a generous 10s deadline.

mod common;

use std::collections::HashMap;
use std::os::fd::{AsRawFd, BorrowedFd, FromRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use common::Compositor;
use wayland_client::backend::ObjectId;
use wayland_client::protocol::{
    wl_buffer, wl_compositor, wl_output, wl_region, wl_registry, wl_shm, wl_shm_pool,
    wl_subcompositor, wl_subsurface, wl_surface,
};
use wayland_client::{delegate_noop, Connection, Dispatch, EventQueue, Proxy, QueueHandle};
use wayland_protocols::xdg::shell::client::{xdg_surface, xdg_toplevel, xdg_wm_base};
use wayland_protocols_wlr::screencopy::v1::client::{
    zwlr_screencopy_frame_v1, zwlr_screencopy_manager_v1,
};

const APP_ID: &str = "surface-tree-stress";
/// Nested chain: each subsurface is the parent of the next.
const DEEP_SUBSURFACES: usize = 64;
/// Wide fan-out: every subsurface is a direct child of the toplevel.
const STAR_SUBSURFACES: usize = 64;
/// Rectangles in each of the input and opaque regions on the root surface.
const REGION_RECTS: usize = 2048;
const ROOT_SIDE: i32 = 256;
const LEAF_SIDE: i32 = 16;

/// Dispatch and flush once, answering whether the connection is still usable.
/// The shape `crash_probes` uses.
fn pump(connection: &Connection, queue: &mut EventQueue<Probe>, probe: &mut Probe) -> bool {
    if let Some(guard) = connection.prepare_read() {
        if let Err(err) = guard.read() {
            let empty = matches!(
                &err,
                wayland_client::backend::WaylandError::Io(e)
                    if e.kind() == std::io::ErrorKind::WouldBlock
            );
            if !empty {
                return false;
            }
        }
    }
    if queue.dispatch_pending(probe).is_err() {
        return false;
    }
    connection.flush().is_ok()
}

/// Pump until `done` answers, or `within` passes. False on either.
fn pump_until(
    connection: &Connection,
    queue: &mut EventQueue<Probe>,
    probe: &mut Probe,
    within: Duration,
    done: impl Fn(&Probe) -> bool,
) -> bool {
    let deadline = Instant::now() + within;
    while Instant::now() < deadline {
        if done(probe) {
            return true;
        }
        if !pump(connection, queue, probe) {
            return false;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    done(probe)
}

fn still_running(compositor: &mut Compositor) -> bool {
    compositor
        .child
        .try_wait()
        .expect("the compositor's own state")
        .is_none()
}

fn connect(compositor: &Compositor) -> (Connection, EventQueue<Probe>, Probe) {
    let runtime = std::env::var_os("XDG_RUNTIME_DIR").expect("XDG_RUNTIME_DIR");
    let display = compositor
        .wayland_display()
        .expect("the compositor never announced a Wayland display");
    let connection = Connection::from_socket(
        UnixStream::connect(PathBuf::from(runtime).join(display)).expect("Wayland socket"),
    )
    .expect("Wayland connection");
    let mut queue = connection.new_event_queue();
    let qh = queue.handle();
    connection.display().get_registry(&qh, ());
    let mut probe = Probe::default();
    queue.roundtrip(&mut probe).expect("Wayland globals");
    (connection, queue, probe)
}

/// `count` distinct ARGB8888 shm buffers of one size, carved out of one pool.
/// ARGB (rather than XRGB) so the compositor actually reads the client's
/// opaque region instead of treating the whole surface as opaque.
fn shm_buffers(
    shm: &wl_shm::WlShm,
    count: usize,
    width: i32,
    height: i32,
    qh: &QueueHandle<Probe>,
) -> (Vec<wl_buffer::WlBuffer>, OwnedFd) {
    let stride = width as usize * 4;
    let size = stride * height as usize;
    let total = size * count;
    let fd = unsafe { libc::memfd_create(c"surface-tree-stress".as_ptr(), 0) };
    assert!(fd >= 0, "memfd_create failed");
    let fd = unsafe { OwnedFd::from_raw_fd(fd) };
    assert_eq!(
        unsafe { libc::ftruncate(fd.as_raw_fd(), total as libc::off_t) },
        0
    );
    let pool = shm.create_pool(
        unsafe { BorrowedFd::borrow_raw(fd.as_raw_fd()) },
        total as i32,
        qh,
        (),
    );
    let buffers = (0..count)
        .map(|i| {
            pool.create_buffer(
                (i * size) as i32,
                width,
                height,
                stride as i32,
                wl_shm::Format::Argb8888,
                qh,
                (),
            )
        })
        .collect();
    pool.destroy();
    (buffers, fd)
}

/// One shm pool and buffer for a screencopy frame, in the format the frame
/// offered.
fn camera_buffer(
    shm: &wl_shm::WlShm,
    width: i32,
    height: i32,
    stride: i32,
    qh: &QueueHandle<Probe>,
) -> (wl_buffer::WlBuffer, OwnedFd) {
    let size = stride as usize * height as usize;
    let fd = unsafe { libc::memfd_create(c"surface-tree-capture".as_ptr(), 0) };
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
    let buffer = pool.create_buffer(0, width, height, stride, wl_shm::Format::Xrgb8888, qh, ());
    pool.destroy();
    (buffer, fd)
}

/// Disjoint 4x4 rectangles laid out on a grid across the root surface. `offset`
/// selects which slice of the grid is used, so the input and opaque regions
/// can be distinct while still disjoint and inside the surface.
fn region_with_rects(
    compositor: &wl_compositor::WlCompositor,
    qh: &QueueHandle<Probe>,
    offset: usize,
    count: usize,
) -> wl_region::WlRegion {
    let region = compositor.create_region(qh, ());
    let cells = (ROOT_SIDE / 4) as usize;
    let grid = cells * cells;
    for i in 0..count {
        let cell = (i + offset) % grid;
        let x = (cell % cells) as i32 * 4;
        let y = (cell / cells) as i32 * 4;
        region.add(x, y, 4, 4);
    }
    region
}

#[derive(Default, Clone)]
struct CaptureState {
    width: i32,
    height: i32,
    stride: i32,
    answered: bool,
    ready: bool,
    failed: bool,
}

#[derive(Default)]
struct Probe {
    compositor: Option<wl_compositor::WlCompositor>,
    shm: Option<wl_shm::WlShm>,
    wm_base: Option<xdg_wm_base::XdgWmBase>,
    subcompositor: Option<wl_subcompositor::WlSubcompositor>,
    screencopy: Option<zwlr_screencopy_manager_v1::ZwlrScreencopyManagerV1>,
    outputs: Vec<wl_output::WlOutput>,
    captures: HashMap<ObjectId, CaptureState>,
    configured: HashMap<ObjectId, u32>,
}

impl Dispatch<wl_registry::WlRegistry, ()> for Probe {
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
            "wl_subcompositor" => {
                state.subcompositor = Some(registry.bind(name, version.min(1), qh, ()))
            }
            "wl_output" => state
                .outputs
                .push(registry.bind(name, version.min(4), qh, ())),
            "zwlr_screencopy_manager_v1" => {
                state.screencopy = Some(registry.bind(name, version.min(3), qh, ()))
            }
            _ => {}
        }
    }
}

delegate_noop!(Probe: ignore wl_compositor::WlCompositor);
delegate_noop!(Probe: ignore wl_shm::WlShm);
delegate_noop!(Probe: ignore wl_shm_pool::WlShmPool);
delegate_noop!(Probe: ignore wl_buffer::WlBuffer);
delegate_noop!(Probe: ignore wl_region::WlRegion);
delegate_noop!(Probe: ignore wl_surface::WlSurface);
delegate_noop!(Probe: ignore wl_subcompositor::WlSubcompositor);
delegate_noop!(Probe: ignore wl_subsurface::WlSubsurface);
delegate_noop!(Probe: ignore wl_output::WlOutput);
delegate_noop!(Probe: ignore zwlr_screencopy_manager_v1::ZwlrScreencopyManagerV1);
delegate_noop!(Probe: ignore xdg_toplevel::XdgToplevel);

impl Dispatch<xdg_wm_base::XdgWmBase, ()> for Probe {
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

impl Dispatch<xdg_surface::XdgSurface, ()> for Probe {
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
            state.configured.insert(surface.id(), serial);
        }
    }
}

impl Dispatch<zwlr_screencopy_frame_v1::ZwlrScreencopyFrameV1, ()> for Probe {
    fn event(
        state: &mut Self,
        frame: &zwlr_screencopy_frame_v1::ZwlrScreencopyFrameV1,
        event: zwlr_screencopy_frame_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some(capture) = state.captures.get_mut(&frame.id()) else {
            return;
        };
        match event {
            zwlr_screencopy_frame_v1::Event::Buffer {
                width,
                height,
                stride,
                ..
            } => {
                capture.width = width as i32;
                capture.height = height as i32;
                capture.stride = stride as i32;
            }
            zwlr_screencopy_frame_v1::Event::BufferDone => capture.answered = true,
            zwlr_screencopy_frame_v1::Event::Ready { .. } => {
                capture.ready = true;
                capture.answered = true;
            }
            zwlr_screencopy_frame_v1::Event::Failed => {
                capture.failed = true;
                capture.answered = true;
            }
            _ => {}
        }
    }
}

impl Probe {
    fn first_output(&self) -> wl_output::WlOutput {
        self.outputs.first().cloned().expect("an output to capture")
    }

    fn capture_output(
        &mut self,
        qh: &QueueHandle<Self>,
    ) -> zwlr_screencopy_frame_v1::ZwlrScreencopyFrameV1 {
        let manager = self.screencopy.as_ref().expect("screencopy manager");
        let frame = manager.capture_output(0, &self.first_output(), qh, ());
        self.captures.insert(frame.id(), CaptureState::default());
        frame
    }
}

#[test]
fn deep_wide_subsurface_tree_and_large_regions_stay_live() {
    let mut compositor = Compositor::builder("surface-tree-stress")
        .prefix("viewport-surface-tree")
        .no_shell()
        .start();

    let (connection, mut queue, mut probe) = connect(&compositor);
    let qh = queue.handle();

    let compositor_global = probe.compositor.clone().expect("wl_compositor");
    let shm = probe.shm.clone().expect("wl_shm");
    let wm_base = probe.wm_base.clone().expect("xdg_wm_base");
    let subcompositor = probe.subcompositor.clone().expect("wl_subcompositor");

    // The toplevel the tree hangs off.
    let root = compositor_global.create_surface(&qh, ());
    let xdg = wm_base.get_xdg_surface(&root, &qh, ());
    let toplevel = xdg.get_toplevel(&qh, ());
    toplevel.set_app_id(APP_ID.to_owned());
    toplevel.set_title(APP_ID.to_owned());
    root.commit();
    assert!(
        pump_until(
            &connection,
            &mut queue,
            &mut probe,
            Duration::from_secs(10),
            |probe| probe.configured.contains_key(&xdg.id())
        ),
        "the toplevel was never configured:\n{}",
        compositor.log()
    );

    let (root_buffers, _root_fd) = shm_buffers(&shm, 1, ROOT_SIDE, ROOT_SIDE, &qh);
    let root_buffer = root_buffers.into_iter().next().expect("root buffer");
    let leaf_total = DEEP_SUBSURFACES + STAR_SUBSURFACES;
    let (leaf_buffers, _leaf_fd) = shm_buffers(&shm, leaf_total, LEAF_SIDE, LEAF_SIDE, &qh);

    // Build the whole tree before committing any of it, so every child's
    // attach/position is in its parent's pending state.
    let mut surfaces = Vec::with_capacity(1 + leaf_total);
    let mut subsurfaces = Vec::with_capacity(leaf_total);
    surfaces.push(root.clone());

    // Wide: 64 direct children laid out in an 8x8 grid over the root.
    for (i, leaf) in leaf_buffers.iter().take(STAR_SUBSURFACES).enumerate() {
        let child = compositor_global.create_surface(&qh, ());
        let subsurface = subcompositor.get_subsurface(&child, &root, &qh, ());
        let x = (i % 8) as i32 * (ROOT_SIDE / 8);
        let y = (i / 8) as i32 * (ROOT_SIDE / 8);
        subsurface.set_position(x, y);
        child.attach(Some(leaf), 0, 0);
        child.damage(0, 0, LEAF_SIDE, LEAF_SIDE);
        surfaces.push(child);
        subsurfaces.push(subsurface);
    }

    // Deep: a 64-long nested chain anchored to the root.
    let mut parent = root.clone();
    for i in 0..DEEP_SUBSURFACES {
        let child = compositor_global.create_surface(&qh, ());
        let subsurface = subcompositor.get_subsurface(&child, &parent, &qh, ());
        subsurface.set_position(1, 1);
        child.attach(Some(&leaf_buffers[STAR_SUBSURFACES + i]), 0, 0);
        child.damage(0, 0, LEAF_SIDE, LEAF_SIDE);
        surfaces.push(child.clone());
        subsurfaces.push(subsurface);
        parent = child;
    }

    // Two 2048-rectangle wl_regions on the root surface. The regions are
    // destroyed immediately after the set requests, which the protocol's
    // copy semantics allow.
    let input_region = region_with_rects(&compositor_global, &qh, 0, REGION_RECTS);
    root.set_input_region(Some(&input_region));
    input_region.destroy();
    let opaque_region = region_with_rects(&compositor_global, &qh, REGION_RECTS, REGION_RECTS);
    root.set_opaque_region(Some(&opaque_region));
    opaque_region.destroy();

    root.attach(Some(&root_buffer), 0, 0);
    root.damage(0, 0, ROOT_SIDE, ROOT_SIDE);

    // Commit children before parents (and finally the root), so synchronized
    // subsurface state is applied in the order the protocol defines.
    for surface in surfaces.iter().skip(1).rev() {
        surface.commit();
    }
    root.commit();
    assert!(
        queue.roundtrip(&mut probe).is_ok(),
        "the compositor dropped the connection while committing the surface tree:\n{}",
        compositor.log()
    );
    assert!(
        still_running(&mut compositor),
        "the compositor died mapping the surface tree:\n{}",
        compositor.log()
    );

    // Ask the shell-facing control socket for the new window: view.query must
    // answer with config and replay a view.added for every mapped window.
    let mut ipc = compositor.connect();
    ipc.send(r#"{"type":"view.query"}"#);
    let replies = ipc.until("view.added");
    assert!(
        replies.iter().any(|message| message["type"] == "config"),
        "view.query was not answered with a config:\n{}",
        compositor.log()
    );
    let added = replies
        .iter()
        .find(|message| message["type"] == "view.added" && message["app_id"] == APP_ID)
        .unwrap_or_else(|| panic!("view.query did not replay {APP_ID}:\n{}", compositor.log()));
    let id = added["id"].as_u64().expect("the view id");

    // Place the window so it is in the Space the frame builder walks.
    ipc.send(&format!(
        r#"{{"type":"view.layout","id":{id},"x":0,"y":0,"width":{ROOT_SIDE},"height":{ROOT_SIDE}}}"#
    ));
    // A second query on the same connection is the barrier: requests are
    // answered in order, so its config means the layout was applied first.
    let _ = ipc.config();
    assert!(
        still_running(&mut compositor),
        "the compositor died placing the surface tree:\n{}",
        compositor.log()
    );

    // Move the pointer over the root's input region (outside the leaf grid),
    // which walks the surface tree and scans all 2048 input-region rectangles.
    ipc.send(r#"{"type":"input.pointer","x":250,"y":4}"#);
    let _ = ipc.drain(Duration::from_millis(300));
    assert!(
        still_running(&mut compositor),
        "the compositor died hit-testing the large input region:\n{}",
        compositor.log()
    );

    // One screencopy frame drives the frame build over the whole tree and
    // must still complete, with a generous deadline: this is liveness, not a
    // latency target.
    let frame = probe.capture_output(&qh);
    assert!(
        pump_until(
            &connection,
            &mut queue,
            &mut probe,
            Duration::from_secs(10),
            |probe| probe
                .captures
                .get(&frame.id())
                .is_some_and(|capture| capture.answered)
        ),
        "the screencopy frame was never answered:\n{}",
        compositor.log()
    );
    let capture = probe
        .captures
        .get(&frame.id())
        .cloned()
        .expect("the capture was registered");
    assert!(
        capture.width > 0 && capture.height > 0 && capture.stride > 0,
        "the screencopy frame offered no buffer:\n{}",
        compositor.log()
    );
    let (buffer, _capture_fd) =
        camera_buffer(&shm, capture.width, capture.height, capture.stride, &qh);
    frame.copy(&buffer);
    assert!(
        pump_until(
            &connection,
            &mut queue,
            &mut probe,
            Duration::from_secs(10),
            |probe| probe
                .captures
                .get(&frame.id())
                .is_some_and(|capture| capture.ready || capture.failed)
        ),
        "the screencopy frame never completed:\n{}",
        compositor.log()
    );
    let capture = probe
        .captures
        .get(&frame.id())
        .expect("the capture was registered");
    assert!(
        capture.ready && !capture.failed,
        "the screencopy frame was refused rather than rendered:\n{}",
        compositor.log()
    );
    assert!(
        still_running(&mut compositor),
        "the compositor died rendering the stress tree:\n{}",
        compositor.log()
    );

    buffer.destroy();
    frame.destroy();
}
