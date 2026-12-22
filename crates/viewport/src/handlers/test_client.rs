// SPDX-License-Identifier: GPL-3.0-or-later
//
// The Wayland test client shared by the handler test modules.
//
// A layer surface, a popup, a configure serial: none of these exist without a
// real protocol connection, so the tests that pin their bookkeeping drive a
// client over a socketpair against a real `ViewportState`. That client is
// here rather than in any one test file because more than one test file needs
// it — `configure_commit_tests` for what a commit does to a surface, and the
// layer-shell placement tests for where the compositor puts one.

use std::io::{Seek, Write};
use std::os::fd::AsFd;
use std::os::unix::net::UnixStream;
use std::sync::Arc;
use std::time::Duration;

use smithay::output::{Mode, Output, PhysicalProperties, Subpixel};
use smithay::reexports::calloop::EventLoop;
use smithay::reexports::wayland_server::Display;
use smithay::utils::Transform;
use wayland_client::backend::WaylandError;
use wayland_client::protocol::{
    wl_buffer, wl_compositor, wl_output, wl_pointer, wl_region, wl_registry, wl_seat, wl_shm,
    wl_shm_pool, wl_subcompositor, wl_subsurface, wl_surface,
};
use wayland_client::{delegate_noop, Connection, Dispatch, EventQueue, QueueHandle, WEnum};
use wayland_protocols::ext::image_capture_source::v1::client::{
    ext_image_capture_source_v1, ext_output_image_capture_source_manager_v1,
};
use wayland_protocols::ext::image_copy_capture::v1::client::{
    ext_image_copy_capture_frame_v1, ext_image_copy_capture_manager_v1,
    ext_image_copy_capture_session_v1,
};
use wayland_protocols::ext::session_lock::v1::client::{
    ext_session_lock_manager_v1, ext_session_lock_surface_v1, ext_session_lock_v1,
};
use wayland_protocols::wp::color_management::v1::client::{
    wp_color_management_surface_v1, wp_color_manager_v1, wp_image_description_v1,
};
use wayland_protocols::wp::color_representation::v1::client::{
    wp_color_representation_manager_v1, wp_color_representation_surface_v1,
};
use wayland_protocols::wp::content_type::v1::client::{
    wp_content_type_manager_v1, wp_content_type_v1,
};
use wayland_protocols::wp::idle_inhibit::zv1::client::{
    zwp_idle_inhibit_manager_v1, zwp_idle_inhibitor_v1,
};
use wayland_protocols::wp::pointer_constraints::zv1::client::{
    zwp_confined_pointer_v1, zwp_locked_pointer_v1, zwp_pointer_constraints_v1,
};
use wayland_protocols::wp::pointer_warp::v1::client::wp_pointer_warp_v1;
use wayland_protocols::wp::tearing_control::v1::client::{
    wp_tearing_control_manager_v1, wp_tearing_control_v1,
};
use wayland_protocols::wp::viewporter::client::{wp_viewport, wp_viewporter};
use wayland_protocols::xdg::activation::v1::client::{xdg_activation_token_v1, xdg_activation_v1};
use wayland_protocols::xdg::decoration::zv1::client::{
    zxdg_decoration_manager_v1, zxdg_toplevel_decoration_v1,
};
use wayland_protocols::xdg::shell::client::{
    xdg_popup, xdg_positioner, xdg_surface, xdg_toplevel, xdg_wm_base,
};
use wayland_protocols::xdg::toplevel_icon::v1::client::{
    xdg_toplevel_icon_manager_v1, xdg_toplevel_icon_v1,
};
use wayland_protocols_wlr::layer_shell::v1::client::{zwlr_layer_shell_v1, zwlr_layer_surface_v1};

use crate::state::ViewportState;

#[derive(Default)]
pub(crate) struct TestClient {
    pub(crate) compositor: Option<wl_compositor::WlCompositor>,
    pub(crate) subcompositor: Option<wl_subcompositor::WlSubcompositor>,
    pub(crate) shm: Option<wl_shm::WlShm>,
    pub(crate) seat: Option<wl_seat::WlSeat>,
    pub(crate) pointer: Option<wl_pointer::WlPointer>,
    pub(crate) wm_base: Option<xdg_wm_base::XdgWmBase>,
    pub(crate) decoration_manager: Option<zxdg_decoration_manager_v1::ZxdgDecorationManagerV1>,
    pub(crate) layer_shell: Option<zwlr_layer_shell_v1::ZwlrLayerShellV1>,
    pub(crate) viewporter: Option<wp_viewporter::WpViewporter>,
    pub(crate) constraints: Option<zwp_pointer_constraints_v1::ZwpPointerConstraintsV1>,
    pub(crate) pointer_warp: Option<wp_pointer_warp_v1::WpPointerWarpV1>,
    pub(crate) activation: Option<xdg_activation_v1::XdgActivationV1>,
    pub(crate) activation_tokens: Vec<String>,
    pub(crate) idle_inhibit: Option<zwp_idle_inhibit_manager_v1::ZwpIdleInhibitManagerV1>,
    pub(crate) tearing_manager: Option<wp_tearing_control_manager_v1::WpTearingControlManagerV1>,
    pub(crate) icon_manager: Option<xdg_toplevel_icon_manager_v1::XdgToplevelIconManagerV1>,
    pub(crate) color_manager: Option<wp_color_manager_v1::WpColorManagerV1>,
    pub(crate) color_rep_manager:
        Option<wp_color_representation_manager_v1::WpColorRepresentationManagerV1>,
    pub(crate) content_type_manager: Option<wp_content_type_manager_v1::WpContentTypeManagerV1>,
    pub(crate) capture_source_manager:
        Option<ext_output_image_capture_source_manager_v1::ExtOutputImageCaptureSourceManagerV1>,
    pub(crate) copy_capture_manager:
        Option<ext_image_copy_capture_manager_v1::ExtImageCopyCaptureManagerV1>,
    pub(crate) output: Option<wl_output::WlOutput>,
    /// Buffer sizes the capture session negotiated, in arrival order.
    pub(crate) capture_buffer_sizes: Vec<(u32, u32)>,
    /// Frame failures by reason value, in arrival order.
    pub(crate) capture_frame_failures: Vec<u32>,
    pub(crate) capture_frame_ready: bool,
    pub(crate) configure_serials: Vec<u32>,
    pub(crate) decoration_modes: Vec<zxdg_toplevel_decoration_v1::Mode>,
    pub(crate) toplevel_sizes: Vec<(i32, i32)>,
    pub(crate) last_toplevel_states: Vec<xdg_toplevel::State>,
    pub(crate) layer_configure_serials: Vec<u32>,
    pub(crate) layer_sizes: Vec<(u32, u32)>,
    pub(crate) popup_done: bool,
    /// `(x, y, width, height)` of every `xdg_popup.configure`, in arrival order.
    pub(crate) popup_configures: Vec<(i32, i32, i32, i32)>,
    /// Every `xdg_popup.repositioned` token, in arrival order.
    pub(crate) popup_repositioned: Vec<u32>,
    pub(crate) session_lock_manager: Option<ext_session_lock_manager_v1::ExtSessionLockManagerV1>,
    pub(crate) session_locked: bool,
    pub(crate) session_finished: bool,
    /// `(serial, width, height)` of every lock-surface configure.
    pub(crate) lock_surface_configures: Vec<(u32, u32, u32)>,
    /// Every bound `wl_output`, in bind order (the harness's first is the
    /// output it mapped; tests that advertise a second append theirs).
    pub(crate) outputs: Vec<wl_output::WlOutput>,
    pub(crate) pointer_pos: Option<(f64, f64)>,
    pub(crate) pointer_enter_serial: Option<u32>,
    /// Every `wl_pointer.button` this client received, in arrival order:
    /// `(button, pressed)`.
    pub(crate) pointer_buttons: Vec<(u32, bool)>,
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
                "wl_subcompositor" => {
                    state.subcompositor = Some(registry.bind(name, version.min(1), qh, ()));
                }
                "wl_shm" => state.shm = Some(registry.bind(name, version.min(1), qh, ())),
                "wl_seat" => {
                    let seat: wl_seat::WlSeat = registry.bind(name, version.min(7), qh, ());
                    state.pointer = Some(seat.get_pointer(qh, ()));
                    state.seat = Some(seat);
                }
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
                "zwp_pointer_constraints_v1" => {
                    state.constraints = Some(registry.bind(name, version.min(1), qh, ()));
                }
                "wp_pointer_warp_v1" => {
                    state.pointer_warp = Some(registry.bind(name, version.min(1), qh, ()));
                }
                "xdg_activation_v1" => {
                    state.activation = Some(registry.bind(name, version.min(1), qh, ()));
                }
                "zwp_idle_inhibit_manager_v1" => {
                    state.idle_inhibit = Some(registry.bind(name, version.min(1), qh, ()));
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
                "wp_content_type_manager_v1" => {
                    state.content_type_manager = Some(registry.bind(name, version.min(1), qh, ()));
                }
                "wl_output" => {
                    let output: wl_output::WlOutput = registry.bind(name, version.min(4), qh, ());
                    state.outputs.push(output.clone());
                    state.output = Some(output);
                }
                "ext_session_lock_manager_v1" => {
                    state.session_lock_manager = Some(registry.bind(name, version.min(1), qh, ()));
                }
                "ext_output_image_capture_source_manager_v1" => {
                    state.capture_source_manager =
                        Some(registry.bind(name, version.min(1), qh, ()));
                }
                "ext_image_copy_capture_manager_v1" => {
                    state.copy_capture_manager = Some(registry.bind(name, version.min(1), qh, ()));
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

impl Dispatch<wl_pointer::WlPointer, ()> for TestClient {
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
                serial,
                surface_x,
                surface_y,
                ..
            } => {
                state.pointer_enter_serial = Some(serial);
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
                state.pointer_pos = None;
            }
            wl_pointer::Event::Button {
                button,
                state: button_state,
                ..
            } => {
                let pressed =
                    matches!(button_state, WEnum::Value(wl_pointer::ButtonState::Pressed));
                state.pointer_buttons.push((button, pressed));
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_seat::WlSeat, ()> for TestClient {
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

delegate_noop!(TestClient: ignore wl_compositor::WlCompositor);
delegate_noop!(TestClient: ignore wl_subcompositor::WlSubcompositor);
delegate_noop!(TestClient: ignore wl_subsurface::WlSubsurface);
delegate_noop!(TestClient: ignore wl_region::WlRegion);
delegate_noop!(TestClient: ignore wl_shm::WlShm);
delegate_noop!(TestClient: ignore wl_shm_pool::WlShmPool);
delegate_noop!(TestClient: ignore wl_surface::WlSurface);
delegate_noop!(TestClient: ignore wl_buffer::WlBuffer);
delegate_noop!(TestClient: ignore wp_content_type_manager_v1::WpContentTypeManagerV1);
delegate_noop!(TestClient: ignore wp_content_type_v1::WpContentTypeV1);
impl Dispatch<xdg_activation_token_v1::XdgActivationTokenV1, ()> for TestClient {
    fn event(
        state: &mut Self,
        _: &xdg_activation_token_v1::XdgActivationTokenV1,
        event: xdg_activation_token_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let xdg_activation_token_v1::Event::Done { token } = event {
            state.activation_tokens.push(token);
        }
    }
}

impl Dispatch<xdg_popup::XdgPopup, ()> for TestClient {
    fn event(
        state: &mut Self,
        _: &xdg_popup::XdgPopup,
        event: xdg_popup::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let xdg_popup::Event::PopupDone = event {
            state.popup_done = true;
        }
        if let xdg_popup::Event::Configure {
            x,
            y,
            width,
            height,
        } = event
        {
            state.popup_configures.push((x, y, width, height));
        }
        if let xdg_popup::Event::Repositioned { token } = event {
            state.popup_repositioned.push(token);
        }
    }
}

impl Dispatch<ext_session_lock_v1::ExtSessionLockV1, ()> for TestClient {
    fn event(
        state: &mut Self,
        _: &ext_session_lock_v1::ExtSessionLockV1,
        event: ext_session_lock_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            ext_session_lock_v1::Event::Locked => state.session_locked = true,
            ext_session_lock_v1::Event::Finished => state.session_finished = true,
            _ => {}
        }
    }
}

impl Dispatch<ext_session_lock_surface_v1::ExtSessionLockSurfaceV1, ()> for TestClient {
    fn event(
        state: &mut Self,
        surface: &ext_session_lock_surface_v1::ExtSessionLockSurfaceV1,
        event: ext_session_lock_surface_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let ext_session_lock_surface_v1::Event::Configure {
            serial,
            width,
            height,
        } = event
        {
            state.lock_surface_configures.push((serial, width, height));
            surface.ack_configure(serial);
        }
    }
}

delegate_noop!(TestClient: ignore ext_session_lock_manager_v1::ExtSessionLockManagerV1);
delegate_noop!(TestClient: ignore xdg_positioner::XdgPositioner);
delegate_noop!(TestClient: ignore wp_viewporter::WpViewporter);
delegate_noop!(TestClient: ignore wp_viewport::WpViewport);
delegate_noop!(TestClient: ignore zwp_pointer_constraints_v1::ZwpPointerConstraintsV1);
delegate_noop!(TestClient: ignore zwp_confined_pointer_v1::ZwpConfinedPointerV1);
delegate_noop!(TestClient: ignore zwp_locked_pointer_v1::ZwpLockedPointerV1);
delegate_noop!(TestClient: ignore wp_pointer_warp_v1::WpPointerWarpV1);
delegate_noop!(TestClient: ignore xdg_activation_v1::XdgActivationV1);
delegate_noop!(TestClient: ignore zwp_idle_inhibit_manager_v1::ZwpIdleInhibitManagerV1);
delegate_noop!(TestClient: ignore zwp_idle_inhibitor_v1::ZwpIdleInhibitorV1);
delegate_noop!(TestClient: ignore wp_tearing_control_manager_v1::WpTearingControlManagerV1);
delegate_noop!(TestClient: ignore wp_tearing_control_v1::WpTearingControlV1);
delegate_noop!(TestClient: ignore wp_color_representation_surface_v1::WpColorRepresentationSurfaceV1);
delegate_noop!(TestClient: ignore xdg_toplevel_icon_v1::XdgToplevelIconV1);
delegate_noop!(TestClient: ignore zxdg_decoration_manager_v1::ZxdgDecorationManagerV1);
delegate_noop!(TestClient: ignore zwlr_layer_shell_v1::ZwlrLayerShellV1);

delegate_noop!(TestClient: ignore ext_image_capture_source_v1::ExtImageCaptureSourceV1);
delegate_noop!(TestClient: ignore ext_output_image_capture_source_manager_v1::ExtOutputImageCaptureSourceManagerV1);
delegate_noop!(TestClient: ignore ext_image_copy_capture_manager_v1::ExtImageCopyCaptureManagerV1);
delegate_noop!(TestClient: ignore wl_output::WlOutput);

impl Dispatch<ext_image_copy_capture_session_v1::ExtImageCopyCaptureSessionV1, ()> for TestClient {
    fn event(
        state: &mut Self,
        _session: &ext_image_copy_capture_session_v1::ExtImageCopyCaptureSessionV1,
        event: ext_image_copy_capture_session_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let ext_image_copy_capture_session_v1::Event::BufferSize { width, height } = event {
            state.capture_buffer_sizes.push((width, height));
        }
    }
}

impl Dispatch<ext_image_copy_capture_frame_v1::ExtImageCopyCaptureFrameV1, ()> for TestClient {
    fn event(
        state: &mut Self,
        _frame: &ext_image_copy_capture_frame_v1::ExtImageCopyCaptureFrameV1,
        event: ext_image_copy_capture_frame_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            ext_image_copy_capture_frame_v1::Event::Failed { reason } => {
                state
                    .capture_frame_failures
                    .push(reason.into_result().map(|r| r as u32).unwrap_or(u32::MAX));
            }
            ext_image_copy_capture_frame_v1::Event::Ready => {
                state.capture_frame_ready = true;
            }
            _ => {}
        }
    }
}

pub(crate) fn make_shm_buffer(
    shm: &wl_shm::WlShm,
    qh: &QueueHandle<TestClient>,
    width: i32,
    height: i32,
    tag: &str,
) -> wl_buffer::WlBuffer {
    make_shm_buffer_format(shm, qh, width, height, tag, wl_shm::Format::Argb8888)
}

/// [`make_shm_buffer`] in a chosen format: capture protocols negotiate
/// `Xrgb8888` only, and Smithay's capture-time validation refuses any
/// other format before the compositor's queue check ever runs.
pub(crate) fn make_shm_buffer_format(
    shm: &wl_shm::WlShm,
    qh: &QueueHandle<TestClient>,
    width: i32,
    height: i32,
    tag: &str,
    format: wl_shm::Format,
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
    let buffer = pool.create_buffer(0, width, height, stride, format, qh, ());
    pool.destroy();
    buffer
}

pub(crate) struct Harness {
    pub(crate) event_loop: EventLoop<'static, ViewportState>,
    pub(crate) state: ViewportState,
    pub(crate) client_state: Arc<crate::state::ClientState>,
    pub(crate) _output: Output,
    pub(crate) connection: Connection,
    pub(crate) queue: EventQueue<TestClient>,
    pub(crate) client: TestClient,
    pub(crate) ipc_socket: std::path::PathBuf,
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
    pub(crate) fn new(tag: &str) -> Self {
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

    pub(crate) fn try_pump(&mut self) -> Result<(), WaylandError> {
        for _ in 0..8 {
            let _ = self.connection.flush();
            let _ = self
                .event_loop
                .dispatch(Duration::from_millis(1), &mut self.state);
            // Mirrors the post-dispatch flush in `main`: a drag ended while
            // Smithay held the pointer grab deferred its re-hit-test.
            self.state.flush_pointer_refresh();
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

    pub(crate) fn pump(&mut self) {
        self.try_pump().expect("client pump");
    }

    pub(crate) fn layout(&mut self, id: u32, width: i32, height: i32, floating: bool) {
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

    pub(crate) fn create_and_map(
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
