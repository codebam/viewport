// SPDX-License-Identifier: GPL-3.0-or-later

use std::io::{Seek, Write};
use std::os::fd::AsFd;
use std::os::unix::net::UnixStream;
use std::sync::Arc;
use std::time::Duration;

use smithay::output::{Mode, Output, PhysicalProperties, Subpixel};
use smithay::reexports::calloop::EventLoop;
use smithay::reexports::wayland_server::Display;
use smithay::utils::Transform;
use smithay::wayland::compositor::{add_blocker, with_states, Barrier};
use wayland_client::backend::WaylandError;
use wayland_client::protocol::{
    wl_buffer, wl_compositor, wl_region, wl_registry, wl_shm, wl_shm_pool, wl_surface,
};
use wayland_client::{delegate_noop, Connection, Dispatch, EventQueue, QueueHandle, WEnum};
use wayland_protocols::wp::color_management::v1::client::{
    wp_color_management_surface_v1, wp_color_manager_v1, wp_image_description_v1,
};
use wayland_protocols::wp::color_representation::v1::client::{
    wp_color_representation_manager_v1, wp_color_representation_surface_v1,
};
use wayland_protocols::wp::tearing_control::v1::client::{
    wp_tearing_control_manager_v1, wp_tearing_control_v1,
};
use wayland_protocols::wp::viewporter::client::{wp_viewport, wp_viewporter};
use wayland_protocols::xdg::decoration::zv1::client::{
    zxdg_decoration_manager_v1, zxdg_toplevel_decoration_v1,
};
use wayland_protocols::xdg::shell::client::{xdg_surface, xdg_toplevel, xdg_wm_base};
use wayland_protocols::xdg::toplevel_icon::v1::client::{
    xdg_toplevel_icon_manager_v1, xdg_toplevel_icon_v1,
};
use wayland_protocols_wlr::layer_shell::v1::client::{zwlr_layer_shell_v1, zwlr_layer_surface_v1};

use crate::state::ViewportState;

#[derive(Default)]
struct TestClient {
    compositor: Option<wl_compositor::WlCompositor>,
    shm: Option<wl_shm::WlShm>,
    wm_base: Option<xdg_wm_base::XdgWmBase>,
    decoration_manager: Option<zxdg_decoration_manager_v1::ZxdgDecorationManagerV1>,
    layer_shell: Option<zwlr_layer_shell_v1::ZwlrLayerShellV1>,
    viewporter: Option<wp_viewporter::WpViewporter>,
    tearing_manager: Option<wp_tearing_control_manager_v1::WpTearingControlManagerV1>,
    icon_manager: Option<xdg_toplevel_icon_manager_v1::XdgToplevelIconManagerV1>,
    color_manager: Option<wp_color_manager_v1::WpColorManagerV1>,
    color_rep_manager: Option<wp_color_representation_manager_v1::WpColorRepresentationManagerV1>,
    configure_serials: Vec<u32>,
    decoration_modes: Vec<zxdg_toplevel_decoration_v1::Mode>,
    toplevel_sizes: Vec<(i32, i32)>,
    last_toplevel_states: Vec<xdg_toplevel::State>,
    layer_configure_serials: Vec<u32>,
    layer_sizes: Vec<(u32, u32)>,
}

impl Dispatch<wl_registry::WlRegistry, ()> for TestClient {
    fn event(
        state: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::Global {
            name,
            interface,
            version,
        } = event
        {
            match interface.as_str() {
                "wl_compositor" => {
                    state.compositor = Some(registry.bind(name, version.min(6), qh, ()));
                }
                "wl_shm" => state.shm = Some(registry.bind(name, version.min(1), qh, ())),
                "xdg_wm_base" => state.wm_base = Some(registry.bind(name, version.min(6), qh, ())),
                "zxdg_decoration_manager_v1" => {
                    state.decoration_manager = Some(registry.bind(name, version.min(1), qh, ()));
                }
                "zwlr_layer_shell_v1" => {
                    state.layer_shell = Some(registry.bind(name, version.min(4), qh, ()));
                }
                "wp_viewporter" => {
                    state.viewporter = Some(registry.bind(name, version.min(1), qh, ()));
                }
                "wp_tearing_control_manager_v1" => {
                    state.tearing_manager = Some(registry.bind(name, version.min(1), qh, ()));
                }
                "xdg_toplevel_icon_manager_v1" => {
                    state.icon_manager = Some(registry.bind(name, version.min(1), qh, ()));
                }
                "wp_color_manager_v1" => {
                    state.color_manager = Some(registry.bind(name, version.min(3), qh, ()));
                }
                "wp_color_representation_manager_v1" => {
                    state.color_rep_manager = Some(registry.bind(name, version.min(1), qh, ()));
                }
                _ => {}
            }
        }
    }
}

impl Dispatch<xdg_wm_base::XdgWmBase, ()> for TestClient {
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

impl Dispatch<xdg_surface::XdgSurface, ()> for TestClient {
    fn event(
        state: &mut Self,
        _: &xdg_surface::XdgSurface,
        event: xdg_surface::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let xdg_surface::Event::Configure { serial } = event {
            state.configure_serials.push(serial);
        }
    }
}

impl Dispatch<xdg_toplevel::XdgToplevel, ()> for TestClient {
    fn event(
        state: &mut Self,
        _: &xdg_toplevel::XdgToplevel,
        event: xdg_toplevel::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let xdg_toplevel::Event::Configure {
            width,
            height,
            states,
        } = event
        {
            state.toplevel_sizes.push((width, height));
            state.last_toplevel_states = states
                .as_chunks::<4>()
                .0
                .iter()
                .filter_map(|&chunk| xdg_toplevel::State::try_from(u32::from_ne_bytes(chunk)).ok())
                .collect();
        }
    }
}

impl Dispatch<zwlr_layer_surface_v1::ZwlrLayerSurfaceV1, ()> for TestClient {
    fn event(
        state: &mut Self,
        _: &zwlr_layer_surface_v1::ZwlrLayerSurfaceV1,
        event: zwlr_layer_surface_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let zwlr_layer_surface_v1::Event::Configure {
            serial,
            width,
            height,
        } = event
        {
            state.layer_configure_serials.push(serial);
            state.layer_sizes.push((width, height));
        }
    }
}

impl Dispatch<xdg_toplevel_icon_manager_v1::XdgToplevelIconManagerV1, ()> for TestClient {
    fn event(
        _: &mut Self,
        _: &xdg_toplevel_icon_manager_v1::XdgToplevelIconManagerV1,
        _: xdg_toplevel_icon_manager_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<zxdg_toplevel_decoration_v1::ZxdgToplevelDecorationV1, ()> for TestClient {
    fn event(
        state: &mut Self,
        _: &zxdg_toplevel_decoration_v1::ZxdgToplevelDecorationV1,
        event: zxdg_toplevel_decoration_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let zxdg_toplevel_decoration_v1::Event::Configure {
            mode: WEnum::Value(mode),
        } = event
        {
            state.decoration_modes.push(mode);
        }
    }
}

impl Dispatch<wp_color_manager_v1::WpColorManagerV1, ()> for TestClient {
    fn event(
        _: &mut Self,
        _: &wp_color_manager_v1::WpColorManagerV1,
        _: wp_color_manager_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wp_image_description_v1::WpImageDescriptionV1, ()> for TestClient {
    fn event(
        _: &mut Self,
        _: &wp_image_description_v1::WpImageDescriptionV1,
        _: wp_image_description_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wp_color_management_surface_v1::WpColorManagementSurfaceV1, ()> for TestClient {
    fn event(
        _: &mut Self,
        _: &wp_color_management_surface_v1::WpColorManagementSurfaceV1,
        _: wp_color_management_surface_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wp_color_representation_manager_v1::WpColorRepresentationManagerV1, ()>
    for TestClient
{
    fn event(
        _: &mut Self,
        _: &wp_color_representation_manager_v1::WpColorRepresentationManagerV1,
        _: wp_color_representation_manager_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

delegate_noop!(TestClient: ignore wl_compositor::WlCompositor);
delegate_noop!(TestClient: ignore wl_region::WlRegion);
delegate_noop!(TestClient: ignore wl_shm::WlShm);
delegate_noop!(TestClient: ignore wl_shm_pool::WlShmPool);
delegate_noop!(TestClient: ignore wl_surface::WlSurface);
delegate_noop!(TestClient: ignore wl_buffer::WlBuffer);
delegate_noop!(TestClient: ignore wp_viewporter::WpViewporter);
delegate_noop!(TestClient: ignore wp_viewport::WpViewport);
delegate_noop!(TestClient: ignore wp_tearing_control_manager_v1::WpTearingControlManagerV1);
delegate_noop!(TestClient: ignore wp_tearing_control_v1::WpTearingControlV1);
delegate_noop!(TestClient: ignore wp_color_representation_surface_v1::WpColorRepresentationSurfaceV1);
delegate_noop!(TestClient: ignore xdg_toplevel_icon_v1::XdgToplevelIconV1);
delegate_noop!(TestClient: ignore zxdg_decoration_manager_v1::ZxdgDecorationManagerV1);
delegate_noop!(TestClient: ignore zwlr_layer_shell_v1::ZwlrLayerShellV1);

fn make_shm_buffer(
    shm: &wl_shm::WlShm,
    qh: &QueueHandle<TestClient>,
    width: i32,
    height: i32,
    tag: &str,
) -> wl_buffer::WlBuffer {
    let stride = width * 4;
    let len = (stride * height) as usize;
    let path = std::env::temp_dir().join(format!(
        "viewport-cfg-shm-{}-{}-{tag}.bin",
        std::process::id(),
        width
    ));
    let mut file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(true)
        .open(&path)
        .expect("open shm backing file");
    let _ = std::fs::remove_file(&path);
    file.write_all(&vec![0xffu8; len]).expect("write shm");
    file.rewind().expect("rewind shm");
    let pool = shm.create_pool(file.as_fd(), len as i32, qh, ());
    let buffer = pool.create_buffer(0, width, height, stride, wl_shm::Format::Argb8888, qh, ());
    pool.destroy();
    buffer
}

struct Harness {
    event_loop: EventLoop<'static, ViewportState>,
    state: ViewportState,
    client_state: Arc<crate::state::ClientState>,
    _output: Output,
    connection: Connection,
    queue: EventQueue<TestClient>,
    client: TestClient,
    ipc_socket: std::path::PathBuf,
}

impl Drop for Harness {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.ipc_socket);
        if let Some(runtime) = std::env::var_os("XDG_RUNTIME_DIR") {
            let wayland = std::path::PathBuf::from(runtime).join(&self.state.socket_name);
            let _ = std::fs::remove_file(&wayland);
            let lock = wayland.with_extension("lock");
            let _ = std::fs::remove_file(lock);
        }
    }
}

impl Harness {
    fn new(tag: &str) -> Self {
        let mut event_loop = EventLoop::<ViewportState>::try_new().expect("event loop");
        let display = Display::<ViewportState>::new().expect("display");
        let mut dh = display.handle();
        let ipc_socket = std::env::temp_dir().join(format!(
            "viewport-cfg-unit-{}-{tag}.sock",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&ipc_socket);
        let mut state =
            ViewportState::new(&mut event_loop, display, Some(ipc_socket.clone()), true)
                .expect("state");

        let output = Output::new(
            "UNIT-1".to_owned(),
            PhysicalProperties {
                size: (0, 0).into(),
                subpixel: Subpixel::Unknown,
                make: "Viewport".to_owned(),
                model: "Unit".to_owned(),
                serial_number: String::new(),
            },
        );
        let mode = Mode {
            size: (1920, 1080).into(),
            refresh: 60_000,
        };
        output.change_current_state(
            Some(mode),
            Some(Transform::Normal),
            None,
            Some((0, 0).into()),
        );
        output.set_preferred(mode);
        state.map_output_at(&output, (0, 0));

        let (server_stream, client_stream) = UnixStream::pair().expect("unix stream pair");
        let client_state = Arc::new(crate::state::ClientState::default());
        dh.insert_client(server_stream, client_state.clone())
            .expect("insert client");

        let connection = Connection::from_socket(client_stream).expect("client connection");
        let queue = connection.new_event_queue();
        let qh = queue.handle();
        connection.display().get_registry(&qh, ());
        let mut h = Self {
            event_loop,
            state,
            client_state,
            _output: output,
            connection,
            queue,
            client: TestClient::default(),
            ipc_socket,
        };
        h.pump();
        h
    }

    fn try_pump(&mut self) -> Result<(), WaylandError> {
        for _ in 0..8 {
            let _ = self.connection.flush();
            let _ = self
                .event_loop
                .dispatch(Duration::from_millis(1), &mut self.state);
            let _ = self.state.display_handle.flush_clients();
            if let Some(guard) = self.connection.prepare_read() {
                match guard.read() {
                    Ok(_) => {}
                    Err(WaylandError::Io(err)) if err.kind() == std::io::ErrorKind::WouldBlock => {}
                    Err(err) => return Err(err),
                }
            }
            let _ = self.queue.dispatch_pending(&mut self.client);
        }
        Ok(())
    }

    fn pump(&mut self) {
        self.try_pump().expect("client pump");
    }

    fn layout(&mut self, id: u32, width: i32, height: i32, floating: bool) {
        self.state.handle_request(viewport_ipc::Request::ViewLayout(
            viewport_ipc::request::ViewLayout {
                id,
                box_: viewport_ipc::geometry::PartialBox {
                    x: Some(10),
                    y: Some(20),
                    width: Some(width),
                    height: Some(height),
                },
                scale: None,
                clip: None,
                frame: None,
                floating,
                square: false,
            },
        ));
    }

    fn create_and_map(
        &mut self,
        width: i32,
        height: i32,
        tag: &str,
    ) -> (
        u32,
        wl_surface::WlSurface,
        xdg_surface::XdgSurface,
        xdg_toplevel::XdgToplevel,
        wl_buffer::WlBuffer,
    ) {
        let qh = self.queue.handle();
        let compositor = self.client.compositor.as_ref().expect("compositor").clone();
        let wm_base = self.client.wm_base.as_ref().expect("wm_base").clone();
        let shm = self.client.shm.as_ref().expect("shm").clone();

        let surface = compositor.create_surface(&qh, ());
        let xdg_surface = wm_base.get_xdg_surface(&surface, &qh, ());
        let toplevel = xdg_surface.get_toplevel(&qh, ());
        toplevel.set_app_id(format!("cfg-{tag}"));
        surface.commit();
        self.pump();

        let serial = self
            .client
            .configure_serials
            .pop()
            .expect("initial configure");
        xdg_surface.ack_configure(serial);
        let buffer = make_shm_buffer(&shm, &qh, width, height, tag);
        surface.attach(Some(&buffer), 0, 0);
        surface.commit();
        self.pump();

        let id = self
            .state
            .views
            .iter()
            .find(|v| v.mapped && v.app_id() == format!("cfg-{tag}"))
            .expect("mapped view")
            .id;
        (id, surface, xdg_surface, toplevel, buffer)
    }
}

#[test]
fn configure_batch_coalesces_storm_and_skips_noop_bounce() {
    let mut h = Harness::new("storm");
    let (id, _surface, _xdg_surface, _toplevel, _buffer) = h.create_and_map(100, 80, "storm");
    h.layout(id, 200, 150, false);
    h.pump();
    h.client.configure_serials.clear();
    h.client.toplevel_sizes.clear();

    // A burst of layouts + focus inside one batch coalesces into a single
    // wire configure carrying the net size, Tiled* flags, and Activated.
    h.state.begin_configure_batch();
    h.layout(id, 300, 200, false);
    h.layout(id, 400, 250, false);
    h.layout(id, 500, 300, false);
    h.state
        .handle_request(viewport_ipc::Request::ViewFocus { id });
    assert!(
        h.client.configure_serials.is_empty(),
        "batching must defer configure emission until batch end"
    );
    h.state.end_configure_batch();
    h.pump();

    assert_eq!(h.client.configure_serials.len(), 1);
    assert_eq!(h.client.toplevel_sizes, vec![(500, 300)]);
    assert!(h
        .client
        .last_toplevel_states
        .contains(&xdg_toplevel::State::Activated));
    assert!(h
        .client
        .last_toplevel_states
        .contains(&xdg_toplevel::State::TiledLeft));

    // A storm that bounces away and back to the current server state emits
    // zero configures once flushed.
    h.client.configure_serials.clear();
    h.client.toplevel_sizes.clear();
    h.state.begin_configure_batch();
    h.layout(id, 640, 480, false);
    h.layout(id, 500, 300, false);
    h.state.end_configure_batch();
    h.pump();
    assert!(
        h.client.configure_serials.is_empty(),
        "no-op bounce inside batch must emit zero configures"
    );

    // Repeating an unchanged decoration refresh emits zero configures.
    h.state.refresh_decoration(id);
    h.pump();
    assert!(
        h.client.configure_serials.is_empty(),
        "unchanged refresh_decoration must emit zero configures"
    );
}

#[test]
fn fullscreen_unfullscreen_resyncs_layout_configure_back_to_tiled_size() {
    let mut h = Harness::new("fs-sync");
    let (id, _surface, _xdg_surface, _toplevel, _buffer) = h.create_and_map(120, 90, "fs-sync");
    h.layout(id, 400, 300, false);
    h.pump();
    h.client.configure_serials.clear();
    h.client.toplevel_sizes.clear();

    h.state
        .handle_request(viewport_ipc::Request::ViewFullscreen {
            id,
            fullscreen: true,
        });
    h.pump();
    assert_eq!(h.client.toplevel_sizes.last().copied(), Some((1920, 1080)));
    assert!(h
        .client
        .last_toplevel_states
        .contains(&xdg_toplevel::State::Fullscreen));

    h.client.toplevel_sizes.clear();
    h.state
        .handle_request(viewport_ipc::Request::ViewFullscreen {
            id,
            fullscreen: false,
        });
    h.pump();
    assert!(!h
        .client
        .last_toplevel_states
        .contains(&xdg_toplevel::State::Fullscreen));

    // Restoring the exact pre-fullscreen layout size (400x300) must still emit
    // a configure resizing the client back down from 1920x1080.
    h.client.toplevel_sizes.clear();
    h.layout(id, 400, 300, false);
    h.pump();
    assert_eq!(h.client.toplevel_sizes, vec![(400, 300)]);
}

#[test]
fn xdg_ack_configure_intermediate_and_invalid_serials() {
    let mut h = Harness::new("xdg-ack");
    let (id, surface, xdg_surface, _toplevel, buffer) = h.create_and_map(100, 80, "xdg-ack");
    h.client.configure_serials.clear();

    h.layout(id, 200, 150, false);
    h.pump();
    h.layout(id, 300, 200, false);
    h.pump();
    h.layout(id, 400, 250, false);
    h.pump();

    assert_eq!(h.client.configure_serials.len(), 3);
    let s1 = h.client.configure_serials[0];
    let s2 = h.client.configure_serials[1];

    // Before ack_configure + commit, committed toplevel state must remain un-updated.
    let committed_before = h
        .state
        .views
        .get(id)
        .unwrap()
        .window
        .toplevel()
        .unwrap()
        .with_committed_state(|state| state.and_then(|s| s.size));
    assert_ne!(committed_before, Some((200, 150).into()));
    assert_ne!(committed_before, Some((300, 200).into()));
    assert_ne!(committed_before, Some((400, 250).into()));

    // Acking intermediate S2 applies S2 on commit without prematurely applying S3.
    xdg_surface.ack_configure(s2);
    surface.commit();
    h.pump();
    let committed_after_s2 = h
        .state
        .views
        .get(id)
        .unwrap()
        .window
        .toplevel()
        .unwrap()
        .with_committed_state(|state| state.and_then(|s| s.size));
    assert_eq!(committed_after_s2, Some((300, 200).into()));

    // Acking already-superseded serial S1 must trigger an xdg_wm_base protocol error.
    xdg_surface.ack_configure(s1);
    assert!(
        h.try_pump().is_err(),
        "regressing xdg ack_configure serial must fail with protocol error"
    );
    drop((buffer, xdg_surface, surface));

    // A bogus never-issued serial on a fresh surface must also trigger a protocol error.
    let mut h2 = Harness::new("xdg-bogus");
    let qh = h2.queue.handle();
    let compositor = h2.client.compositor.as_ref().expect("compositor").clone();
    let wm_base = h2.client.wm_base.as_ref().expect("wm_base").clone();
    let s = compositor.create_surface(&qh, ());
    let x = wm_base.get_xdg_surface(&s, &qh, ());
    let _t = x.get_toplevel(&qh, ());
    s.commit();
    h2.pump();
    x.ack_configure(999_999);
    assert!(
        h2.try_pump().is_err(),
        "bogus xdg ack_configure serial must fail with protocol error"
    );
}

#[test]
fn layer_ack_configure_intermediate_and_invalid_serials() {
    let mut h = Harness::new("layer-ack");
    let qh = h.queue.handle();
    let compositor = h.client.compositor.as_ref().expect("compositor").clone();
    let layer_shell = h.client.layer_shell.as_ref().expect("layer_shell").clone();
    let shm = h.client.shm.as_ref().expect("shm").clone();

    let surface = compositor.create_surface(&qh, ());
    let layer = layer_shell.get_layer_surface(
        &surface,
        None,
        wayland_protocols_wlr::layer_shell::v1::client::zwlr_layer_shell_v1::Layer::Top,
        "cfg-layer".to_owned(),
        &qh,
        (),
    );
    layer.set_size(200, 100);
    surface.commit();
    h.pump();

    let s1 = h
        .client
        .layer_configure_serials
        .pop()
        .expect("initial layer configure");
    layer.ack_configure(s1);
    let buf1 = make_shm_buffer(&shm, &qh, 200, 100, "layer1");
    surface.attach(Some(&buf1), 0, 0);
    surface.commit();
    h.pump();

    // Trigger S2 (240x100) then S3 (300x100).
    h.client.layer_configure_serials.clear();
    layer.set_size(240, 100);
    surface.commit();
    h.pump();
    layer.set_size(300, 100);
    surface.commit();
    h.pump();
    assert_eq!(h.client.layer_configure_serials.len(), 2);
    let s2 = h.client.layer_configure_serials[0];

    // Acking S2 and committing commits 240x100, NOT S3 (300x100).
    layer.ack_configure(s2);
    let buf2 = make_shm_buffer(&shm, &qh, 240, 100, "layer2");
    surface.attach(Some(&buf2), 0, 0);
    surface.commit();
    h.pump();

    let committed_size = {
        let map = smithay::desktop::layer_map_for_output(&h._output);
        let size = map
            .layers()
            .find(|l| l.namespace() == "cfg-layer")
            .expect("layer surface")
            .layer_surface()
            .with_committed_state(|state| state.and_then(|s| s.size));
        size
    };
    assert_eq!(committed_size, Some((240, 100).into()));

    // Already-superseded S1 must fail with invalid_surface_state.
    layer.ack_configure(s1);
    assert!(
        h.try_pump().is_err(),
        "regressing layer ack_configure serial must fail with protocol error"
    );
    drop((buf1, buf2, layer, surface));

    // Bogus never-issued serial on a fresh layer surface must also fail.
    let mut h2 = Harness::new("layer-bogus");
    let qh2 = h2.queue.handle();
    let compositor2 = h2.client.compositor.as_ref().expect("compositor").clone();
    let layer_shell2 = h2.client.layer_shell.as_ref().expect("layer_shell").clone();
    let s = compositor2.create_surface(&qh2, ());
    let l = layer_shell2.get_layer_surface(
        &s,
        None,
        wayland_protocols_wlr::layer_shell::v1::client::zwlr_layer_shell_v1::Layer::Top,
        "cfg-layer-bogus".to_owned(),
        &qh2,
        (),
    );
    l.set_size(100, 50);
    s.commit();
    h2.pump();
    l.ack_configure(999_999);
    assert!(
        h2.try_pump().is_err(),
        "bogus layer ack_configure serial must fail with protocol error"
    );
}

#[test]
fn pending_double_buffered_state_does_not_leak_before_commit() {
    let mut h = Harness::new("double-buf");
    let (id, surface, xdg_surface, toplevel, _buffer) = h.create_and_map(160, 120, "double-buf");
    let qh = h.queue.handle();

    let viewporter = h.client.viewporter.as_ref().expect("viewporter").clone();
    let viewport = viewporter.get_viewport(&surface, &qh, ());
    let tearing_mgr = h
        .client
        .tearing_manager
        .as_ref()
        .expect("tearing manager")
        .clone();
    let tearing = tearing_mgr.get_tearing_control(&surface, &qh, ());
    let icon_mgr = h
        .client
        .icon_manager
        .as_ref()
        .expect("icon manager")
        .clone();
    let icon = icon_mgr.create_icon(&qh, ());
    icon.set_name("pending-icon".to_owned());

    let compositor = h.client.compositor.as_ref().expect("compositor").clone();
    let region = compositor.create_region(&qh, ());
    region.add(0, 0, 50, 40);

    // Stage pending requests across multiple double-buffered protocols WITHOUT
    // calling `surface.commit()`.
    toplevel.set_min_size(320, 240);
    toplevel.set_max_size(640, 480);
    xdg_surface.set_window_geometry(10, 10, 100, 80);
    viewport.set_destination(120, 90);
    surface.set_input_region(Some(&region));
    tearing.set_presentation_hint(wp_tearing_control_v1::PresentationHint::Async);
    icon_mgr.set_icon(&toplevel, Some(&icon));
    h.pump();

    let view = h.state.views.get(id).expect("view");
    assert_eq!(view.min_size(), (0, 0));
    assert_eq!(view.natural_size(), (160, 120));
    assert_eq!(view.icon, None);
    let wl_root = view.surface().expect("wl_surface");
    assert!(!h.state.tearing_state.wants_tearing(&wl_root));

    // Commit applies all staged double-buffered properties atomically.
    surface.commit();
    h.pump();

    let view = h.state.views.get(id).expect("view");
    assert_eq!(view.min_size(), (320, 240));
    assert_eq!(view.natural_size(), (100, 80));
    assert_eq!(view.icon.as_deref(), Some("pending-icon"));
    assert!(h.state.tearing_state.wants_tearing(&wl_root));

    // Destroying wp_tearing_control_v1 also stages double-buffered vsync reset
    // until the next commit.
    tearing.destroy();
    h.pump();
    assert!(
        h.state.tearing_state.wants_tearing(&wl_root),
        "tearing hint must not clear before commit after control destroy"
    );
    surface.commit();
    h.pump();
    assert!(!h.state.tearing_state.wants_tearing(&wl_root));
}

#[test]
fn pre_initial_commit_requests_defer_configure_and_resolve_decorate_rule() {
    let mut h = Harness::new("pre-init-rule");
    h.state.config.rules = Some(serde_json::json!([
        { "app_id": "rule-csd", "decorate": false }
    ]));

    let qh = h.queue.handle();
    let compositor = h.client.compositor.as_ref().expect("compositor").clone();
    let wm_base = h.client.wm_base.as_ref().expect("wm_base").clone();
    let decoration_manager = h
        .client
        .decoration_manager
        .as_ref()
        .expect("decoration manager")
        .clone();

    let surface = compositor.create_surface(&qh, ());
    let xdg_surface = wm_base.get_xdg_surface(&surface, &qh, ());
    let toplevel = xdg_surface.get_toplevel(&qh, ());
    let decoration = decoration_manager.get_toplevel_decoration(&toplevel, &qh, ());

    // Stage requests BEFORE the initial wl_surface.commit: none of these may
    // emit a premature xdg_surface.configure or freeze a pre-app_id mode.
    decoration.set_mode(zxdg_toplevel_decoration_v1::Mode::ServerSide);
    toplevel.set_fullscreen(None);
    toplevel.set_maximized();
    toplevel.set_app_id("rule-csd".to_owned());
    h.pump();

    assert!(
        h.client.configure_serials.is_empty(),
        "must not emit xdg_surface.configure before initial commit: {:?}",
        h.client.configure_serials
    );
    assert!(
        h.client.decoration_modes.is_empty(),
        "must not emit decoration configure before initial commit: {:?}",
        h.client.decoration_modes
    );

    // Initial unbuffered commit now receives one configure carrying the
    // app_id-matched ClientSide decoration mode and both requested states.
    surface.commit();
    h.pump();

    assert_eq!(h.client.configure_serials.len(), 1);
    assert_eq!(
        h.client.decoration_modes.last().copied(),
        Some(zxdg_toplevel_decoration_v1::Mode::ClientSide)
    );
    assert!(h
        .client
        .last_toplevel_states
        .contains(&xdg_toplevel::State::Fullscreen));
    assert!(h
        .client
        .last_toplevel_states
        .contains(&xdg_toplevel::State::Maximized));

    drop((decoration, toplevel, xdg_surface, surface));
}

#[test]
fn blocked_commit_isolates_double_buffered_tearing_color_and_representation() {
    let mut h = Harness::new("tx-isolation");
    let (id, surface, _xdg_surface, _toplevel, buffer1) = h.create_and_map(120, 90, "tx-iso");
    let wl_root = h.state.views.get(id).unwrap().surface().unwrap();
    let qh = h.queue.handle();

    let tearing_mgr = h
        .client
        .tearing_manager
        .as_ref()
        .expect("tearing manager")
        .clone();
    let tearing = tearing_mgr.get_tearing_control(&surface, &qh, ());
    let color_mgr = h
        .client
        .color_manager
        .as_ref()
        .expect("color manager")
        .clone();
    let color_surf = color_mgr.get_surface(&surface, &qh, ());
    let desc_scrgb = color_mgr.create_windows_scrgb(&qh, ());
    let rep_mgr = h
        .client
        .color_rep_manager
        .as_ref()
        .expect("color representation manager")
        .clone();
    let rep_surf = rep_mgr.get_surface(&surface, &qh, ());
    h.pump();

    // Queue commit N with tearing=Async, scRGB colour description, and Bt709
    // YCbCr representation while holding it behind a blocker (simulating
    // wp_fifo_v1 / sync transaction).
    let barrier = Barrier::new(false);
    add_blocker(&wl_root, barrier.clone());

    tearing.set_presentation_hint(wp_tearing_control_v1::PresentationHint::Async);
    color_surf.set_image_description(
        &desc_scrgb,
        wayland_protocols::wp::color_management::v1::client::wp_color_manager_v1::RenderIntent::Perceptual,
    );
    rep_surf.set_coefficients_and_range(
        wp_color_representation_surface_v1::Coefficients::Bt709,
        wp_color_representation_surface_v1::Range::Limited,
    );
    surface.commit();
    h.pump();

    // Commit N is still blocked: none of its state may be committed yet.
    assert!(!h.state.tearing_state.wants_tearing(&wl_root));
    let committed_color = with_states(&wl_root, |states| {
        states
            .data_map
            .get::<crate::color_management::SurfaceColor>()
            .and_then(|c| c.0.lock().ok().and_then(|s| *s))
    });
    assert_eq!(committed_color, None);

    // Stage frame N+1 requests WITHOUT committing them while commit N is still
    // queued in its blocked Transaction.
    tearing.set_presentation_hint(wp_tearing_control_v1::PresentationHint::Vsync);
    color_surf.unset_image_description();
    rep_surf.destroy();
    h.pump();

    // Release commit N: Transaction N must apply N's snapshotted Async/scRGB/Bt709
    // state rather than leaking N+1's uncommitted Vsync/unset/destroy!
    barrier.signal();
    let dh = h.state.display_handle.clone();
    h.client_state
        .compositor_state
        .blocker_cleared(&mut h.state, &dh);
    h.pump();

    assert!(
        h.state.tearing_state.wants_tearing(&wl_root),
        "blocked commit N must apply snapshotted Async tearing hint"
    );
    let color_after_n = with_states(&wl_root, |states| {
        states
            .data_map
            .get::<crate::color_management::SurfaceColor>()
            .and_then(|c| c.0.lock().ok().and_then(|s| *s))
    });
    assert!(
        color_after_n.is_some(),
        "blocked commit N must apply snapshotted scRGB color description"
    );
    let rep_after_n = with_states(&wl_root, |states| {
        states
            .data_map
            .get::<crate::color_representation::SurfaceRepresentation>()
            .and_then(|r| r.0.lock().ok().and_then(|s| *s))
    });
    assert!(
        rep_after_n.is_some_and(|r| !r.is_empty()),
        "blocked commit N must apply snapshotted YCbCr representation"
    );

    // Recreate wp_color_representation_surface_v1 AFTER rep_surf.destroy() (which
    // staged None for frame N+1), set PremultipliedElectrical alpha, and commit an
    // RGB SHM buffer: must NOT resurrect commit N's Bt709 YCbCr coefficients or
    // raise PixelFormat protocol error.
    let rep_surf2 = rep_mgr.get_surface(&surface, &qh, ());
    rep_surf2
        .set_alpha_mode(wp_color_representation_surface_v1::AlphaMode::PremultipliedElectrical);
    let shm = h.client.shm.as_ref().expect("shm").clone();
    let buffer2 = make_shm_buffer(&shm, &qh, 120, 90, "tx-rgb");
    surface.attach(Some(&buffer2), 0, 0);
    surface.commit();
    h.try_pump()
        .expect("recreated color representation after destroy must not resurrect YCbCr");

    let rep_after_n1 = with_states(&wl_root, |states| {
        states
            .data_map
            .get::<crate::color_representation::SurfaceRepresentation>()
            .and_then(|r| r.0.lock().ok().and_then(|s| *s))
    });
    assert!(
        rep_after_n1.is_none_or(|r| r.is_empty()),
        "recreated representation after destroy must commit empty, got {rep_after_n1:?}"
    );
    assert!(!h.state.tearing_state.wants_tearing(&wl_root));

    drop((
        buffer1, buffer2, rep_surf2, desc_scrgb, color_surf, tearing, surface,
    ));
}
